// Derived from php-src Zend/Optimizer/pass1.c, Zend/Optimizer/block_pass.c, Zend/Optimizer/pass3.c, Zend/Optimizer/optimize_func_calls.c, Zend/Optimizer/sccp.c, Zend/Optimizer/dce.c, Zend/Optimizer/zend_optimizer.c. Similarity metric to original: 8%
//   pass1.c, block_pass.c, pass3.c, zend_optimizer.c: Copyright © The PHP Group and Contributors. Authors: Andi Gutmans <andi@php.net>, Zeev Suraski <zeev@php.net>, Stanislav Malyshev <stas@zend.com>, Dmitry Stogov <dmitry@php.net>
//   optimize_func_calls.c: Copyright © The PHP Group and Contributors. Authors: Dmitry Stogov <dmitry@php.net>, Xinchen Hui <laruence@php.net>
//   sccp.c, dce.c: Copyright © The PHP Group and Contributors. Authors: Nikita Popov <nikic@php.net>, Dmitry Stogov <dmitry@php.net>
// Rust port: Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// SPDX-License-Identifier: BSD-3-Clause
//! Zend opline ([`ZLine`]) optimization passes for `opcache.opt_debug_level`,
//! ported off the legacy `opcode::Op` optimizer so `opt_debug_level` dumps run
//! directly on `code.zend` (`zend_execute::OpArray`) with zero legacy compiler
//! involvement.

#![allow(clippy::too_many_lines, clippy::match_same_arms)]

use super::lower_zend::{ClassConstRef, Known, Resolver};
use super::model::{StackOf, ZLine, Z};
use super::passes;
use crate::compiler::optimizer::{
    is_disabled_function, PASS_1, PASS_14, PASS_16, PASS_2, PASS_3, PASS_4, PASS_5, PASS_6, PASS_8,
};
use crate::func::{flags, Fun, UserFunction};
use crate::zend_op::{op, rt_constant, IS_CONST, IS_UNUSED};
use php_runtime::error::CollectingContext;
use php_runtime::{ArrayKey, BinaryOp, Kind, Value, ZArray, ZStr};
use std::collections::{HashMap, HashSet};

/// Context for optimizing one op array's [`ZLine`]s.
pub(crate) struct ZOptCtx<'a> {
    pub func: &'a UserFunction,
    pub is_main: bool,
    pub scope: Option<&'a [u8]>,
    pub ncv: usize,
    pub res: &'a Resolver<'a>,
    /// Exception table targets (in `ZLine` indices after `resolve_labels`):
    /// `(try_start, catch, finally, finally_end)`.
    pub try_targets: Vec<usize>,
    /// Whether this function has any try/catch/finally table.
    pub has_try: bool,
    /// `ZEND_ACC_HAS_FINALLY_BLOCK`: one of its `try`s has a `finally`.
    pub has_finally: bool,
}

/// Runs the `opcache.optimization_level`-gated optimization passes on `lines`
/// (whose labels are already `Z::ZLabel` indices into `lines`).
pub(crate) fn optimize_zlines(lines: &mut [ZLine], ctx: &ZOptCtx<'_>) {
    optimize_zlines_ex(lines, ctx, ctx.res.level);
}

/// [`optimize_zlines`] as far as `zend_optimize` goes before the call
/// graph's DFA pass (`zend_dfa_optimize_op_array` runs SCCP, pass 8, and
/// DCE, pass 14, after its "before dfa pass" dump).
pub(crate) fn optimize_zlines_before_dfa(lines: &mut [ZLine], ctx: &ZOptCtx<'_>) {
    optimize_zlines_ex(lines, ctx, ctx.res.level & !(PASS_8 | PASS_14));
}

fn optimize_zlines_ex(lines: &mut [ZLine], ctx: &ZOptCtx<'_>, level: u32) {
    const ROUNDS: usize = 8;
    if lines.is_empty() {
        return;
    }
    // SCCP (pass 8) and DCE (pass 14) are the DFA pass's, which runs only
    // with pass 6 (`zend_optimize_script`, `zend_optimize`).
    let level = if level & PASS_6 == 0 {
        level & !(PASS_8 | PASS_14)
    } else {
        level
    };
    // `zend_compile_assign` compiles `[$a, $b] = [$x, $y]` without building
    // the array even at `opcache.optimization_level=0` (`list_assign_from_array_literal`).
    {
        let targets = jump_target_set(lines, &ctx.try_targets);
        for i in 0..lines.len() {
            if lines[i].op == "INIT_ARRAY" && !lines[i].ext.contains("(ref)") {
                if let Some(arr_t) = lines[i].res.tmp() {
                    try_elide_list_array(lines, i, arr_t, &targets);
                }
            }
        }
    }
    if level == 0 {
        return;
    }

    // Initial pass 4: upgrade known calls & frameless/nodiscard before folding.
    if level & PASS_4 != 0 {
        optimize_calls(lines, ctx);
    }

    // `zend_optimize_cfg` (pass 5) runs once, before the DFA passes: the
    // constants SCCP puts into `ECHO`s later are not merged.
    let mut sccp_ran = false;
    // The DFA pass (SCCP with pass 8, DCE with pass 14) runs once, last, on
    // the SSA form ([`super::ssa::run_dfa`]); where that declines the op
    // array the heuristic DCE goes round with the other passes.
    let ssa_dfa = level & (PASS_8 | PASS_14) != 0 && !ctx.has_try && passes::dfa_allowed(lines);
    for round in 0..ROUNDS {
        let mut changed = false;

        if level & (PASS_1 | PASS_2) != 0 {
            changed |= pass1_local(lines, ctx, level);
        }
        if level & PASS_4 != 0 {
            changed |= optimize_calls(lines, ctx);
            changed |= fold_pure_calls(lines);
        }
        if level & PASS_16 != 0 {
            changed |= inline_literal_calls(lines, ctx);
        }
        if level & PASS_3 != 0 {
            changed |= pass3_jumps(lines, ctx.has_finally);
        }
        if level & PASS_5 != 0 {
            changed |= pass5_blocks(lines, ctx, level & PASS_14 != 0 && !ssa_dfa);
            if !sccp_ran {
                changed |= merge_const_echos(lines, &ctx.try_targets);
            }
        }
        if level & PASS_8 != 0 {
            changed |= pass8_sccp(lines, ctx);
            sccp_ran = true;
        }
        if level & (PASS_5 | PASS_14) != 0 {
            changed |= drop_unreachable(lines, &ctx.try_targets);
        }
        if ssa_dfa {
            if !changed || round + 1 == ROUNDS {
                dfa_pass(lines, ctx, level);
                break;
            }
        } else if level & PASS_14 != 0 {
            changed |= dfa_pass(lines, ctx, level);
        }

        if !changed {
            break;
        }
    }
}

/// `zend_try_inline_call` directly on `func.code.zend`: returns the constant
/// value when `func` does nothing but receive its arguments and return a
/// literal.
pub(crate) fn literal_return_value_zend(
    f: &UserFunction,
    sent: u32,
    static_call: bool,
    result_used: bool,
) -> Option<Value> {
    use crate::types::mask as m;
    let no_discard = if result_used { 0 } else { flags::NODISCARD };
    if f.flags
        & (flags::ABSTRACT
            | flags::DEPRECATED
            | flags::VARIADIC
            | flags::RETURN_REF
            | flags::NO_BODY
            | no_discard)
        != 0
        || f.is_generator()
        || f.is_closure()
        || sent < f.required
        || (static_call && f.flags & flags::STATIC == 0)
        || f.params
            .iter()
            .any(|p| p.by_ref || p.variadic || p.ty.is_some())
    {
        return None;
    }
    let oa = f.code.zend.get()?;
    if !oa.static_variables.is_empty() {
        return None;
    }
    if f.params.iter().skip(sent as usize).any(|p| {
        !matches!(
            p.default_expr.as_deref(),
            Some(crate::class::ConstExpr::Value(_))
        )
    }) {
        return None;
    }
    let ops = oa.block.ops();
    let first = ops.iter().find(|o| {
        !matches!(
            o.opcode,
            op::NOP | op::RECV | op::RECV_INIT | op::RECV_VARIADIC
        )
    })?;
    if first.opcode != op::RETURN {
        return None;
    }
    let v = if first.op1_type == IS_CONST {
        // SAFETY: `first` is inside `oa.block.ops()`.
        unsafe { (*rt_constant(std::ptr::from_ref(first), first.op1)).clone() }
    } else if first.op1_type == IS_UNUSED
        && f.return_type
            .as_deref()
            .is_none_or(crate::types::TypeDecl::is_void)
    {
        Value::Null
    } else {
        return None;
    };
    if let Some(rt) = &f.return_type {
        let mixed =
            rt.classes.is_empty() && rt.intersections.is_empty() && rt.mask & m::ANY == m::ANY;
        // `void` compiles to a bare `RETURN null` (`zend_try_inline_call`
        // reads the ops, not the type).
        if !mixed && !rt.is_void() {
            let bit = value_type_mask(&v);
            if bit == 0 || rt.mask & bit == 0 {
                return None;
            }
        }
    }
    Some(v)
}

fn value_type_mask(v: &Value) -> u32 {
    use crate::types::mask as m;
    match v.kind() {
        Kind::Undef | Kind::Null => m::NULL,
        Kind::Bool(false) => m::FALSE,
        Kind::Bool(true) => m::TRUE,
        Kind::Int(_) => m::LONG,
        Kind::Float(_) => m::DOUBLE,
        Kind::Str(_) => m::STRING,
        Kind::Array(_) => m::ARRAY,
        _ => 0,
    }
}

pub(in crate::compiler::optimizer::dump) fn const_truthiness(v: &Value) -> Option<bool> {
    match v.kind() {
        Kind::Undef | Kind::Null => Some(false),
        Kind::Bool(b) => Some(*b),
        Kind::Int(i) => Some(*i != 0),
        Kind::Float(f) => Some(*f != 0.0),
        Kind::Str(s) => Some(!s.is_empty() && s.as_bytes() != b"0"),
        Kind::Array(a) => Some(!a.is_empty()),
        _ => None,
    }
}

pub(in crate::compiler::optimizer::dump) fn same_constant(a: &Value, b: &Value) -> bool {
    match (a.kind(), b.kind()) {
        (Kind::Float(x), Kind::Float(y)) => x.to_bits() == y.to_bits(),
        (Kind::Array(x), Kind::Array(y)) => {
            x.len() == y.len()
                && x.iter()
                    .zip(y.iter())
                    .all(|((ka, va), (kb, vb))| ka == kb && same_constant(va, vb))
        }
        _ => php_runtime::ops::is_identical(a, b).unwrap_or(false),
    }
}

fn is_plain_const(v: &Value) -> bool {
    v.ty_in(
        php_runtime::tymask::UNDEF
            | php_runtime::tymask::NULL
            | php_runtime::tymask::BOOL
            | php_runtime::tymask::LONG
            | php_runtime::tymask::DOUBLE
            | php_runtime::tymask::STRING
            | php_runtime::tymask::ARRAY,
    )
}

pub(in crate::compiler::optimizer::dump) fn fold_bin_zop(
    op: &str,
    a: &Value,
    b: &Value,
) -> Option<Value> {
    if matches!(
        (a.kind(), b.kind()),
        (
            Kind::Array(_) | Kind::Object(_) | Kind::Reference(_) | Kind::Resource(_),
            _
        ) | (
            _,
            Kind::Array(_) | Kind::Object(_) | Kind::Reference(_) | Kind::Resource(_)
        )
    ) {
        // `===` / `!==` on arrays of plain constants fold too.
        if matches!(op, "IS_IDENTICAL" | "IS_NOT_IDENTICAL")
            && is_plain_const(a)
            && is_plain_const(b)
        {
            let eq = php_runtime::ops::is_identical(a, b).ok()?;
            return Some(Value::Bool(if op == "IS_IDENTICAL" { eq } else { !eq }));
        }
        return None;
    }
    let arith = match op {
        "ADD" => Some(BinaryOp::Add),
        "SUB" => Some(BinaryOp::Sub),
        "MUL" => Some(BinaryOp::Mul),
        "DIV" => Some(BinaryOp::Div),
        "MOD" => Some(BinaryOp::Mod),
        "SL" => Some(BinaryOp::ShiftLeft),
        "SR" => Some(BinaryOp::ShiftRight),
        "CONCAT" | "FAST_CONCAT" => Some(BinaryOp::Concat),
        "BW_OR" => Some(BinaryOp::BitOr),
        "BW_AND" => Some(BinaryOp::BitAnd),
        "BW_XOR" => Some(BinaryOp::BitXor),
        "POW" => Some(BinaryOp::Pow),
        _ => None,
    };
    if let Some(bop) = arith {
        let mut ctx = CollectingContext::new();
        let res = php_runtime::ops::binary_op(bop, a, b, &mut ctx).ok()?;
        return ctx.diagnostics.is_empty().then_some(res);
    }
    let mut ctx = CollectingContext::new();
    match op {
        "BOOL_XOR" => Some(Value::Bool(const_truthiness(a)? ^ const_truthiness(b)?)),
        "IS_IDENTICAL" => Some(Value::Bool(php_runtime::ops::is_identical(a, b).ok()?)),
        "IS_NOT_IDENTICAL" => Some(Value::Bool(!php_runtime::ops::is_identical(a, b).ok()?)),
        "IS_EQUAL" => {
            let r = php_runtime::ops::is_equal(a, b, &mut ctx).ok()?;
            ctx.diagnostics.is_empty().then_some(Value::Bool(r))
        }
        "IS_NOT_EQUAL" => {
            let r = php_runtime::ops::is_not_equal(a, b, &mut ctx).ok()?;
            ctx.diagnostics.is_empty().then_some(Value::Bool(r))
        }
        "IS_SMALLER" => {
            let r = php_runtime::ops::is_smaller(a, b, &mut ctx).ok()?;
            ctx.diagnostics.is_empty().then_some(Value::Bool(r))
        }
        "IS_SMALLER_OR_EQUAL" => {
            let r = php_runtime::ops::is_smaller_or_equal(a, b, &mut ctx).ok()?;
            ctx.diagnostics.is_empty().then_some(Value::Bool(r))
        }
        "SPACESHIP" => {
            let ord = php_runtime::ops::compare(a, b, &mut ctx).ok()?;
            ctx.diagnostics
                .is_empty()
                .then(|| Value::Int(i64::from(ord.signum())))
        }
        _ => None,
    }
}

fn fold_cast_ext(ext: &str, v: &Value) -> Option<Value> {
    if matches!(
        v.kind(),
        Kind::Object(_) | Kind::Reference(_) | Kind::Resource(_)
    ) {
        return None;
    }
    match ext.trim() {
        "(null)" => Some(Value::Null),
        "(long)" => {
            let mut ctx = CollectingContext::new();
            let res = v.to_long(&mut ctx).ok()?;
            ctx.diagnostics.is_empty().then_some(Value::Int(res))
        }
        "(double)" => {
            let mut ctx = CollectingContext::new();
            let res = v.to_double(&mut ctx).ok()?;
            ctx.diagnostics.is_empty().then_some(Value::Float(res))
        }
        "(string)" => {
            if v.ty_in(php_runtime::tymask::DOUBLE) {
                return None;
            }
            let mut ctx = CollectingContext::new();
            let res = v.to_zstr(&mut ctx).ok()?;
            ctx.diagnostics.is_empty().then_some(Value::Str(res))
        }
        "(array)" => match v.kind() {
            Kind::Undef | Kind::Null => Some(Value::Array(ZArray::new())),
            Kind::Array(a) => Some(Value::Array(a.clone())),
            _ => {
                let mut arr = ZArray::new();
                let _ = arr.make_mut().push(v.clone());
                Some(Value::Array(arr))
            }
        },
        _ => None,
    }
}

fn fold_unary_zop(op: &str, ext: &str, a: &Value) -> Option<Value> {
    match op {
        "BOOL" => Some(Value::Bool(const_truthiness(a)?)),
        "BOOL_NOT" => Some(Value::Bool(!const_truthiness(a)?)),
        "BW_NOT" => {
            if matches!(
                a.kind(),
                Kind::Array(_) | Kind::Object(_) | Kind::Reference(_) | Kind::Resource(_)
            ) {
                return None;
            }
            let mut ctx = CollectingContext::new();
            let res = php_runtime::ops::bit_not(a, &mut ctx).ok()?;
            ctx.diagnostics.is_empty().then_some(res)
        }
        "CAST" => fold_cast_ext(ext, a),
        "STRLEN" => match a.kind() {
            Kind::Str(s) => Some(Value::Int(i64::try_from(s.len()).ok()?)),
            _ => None,
        },
        "COUNT" => match a.kind() {
            Kind::Array(arr) => Some(Value::Int(i64::try_from(arr.len()).ok()?)),
            _ => None,
        },
        "GET_TYPE" => Some(Value::Str(ZStr::from(match a.kind() {
            Kind::Undef | Kind::Null => &b"NULL"[..],
            Kind::Bool(_) => b"boolean",
            Kind::Int(_) => b"integer",
            Kind::Float(_) => b"double",
            Kind::Str(_) => b"string",
            Kind::Array(_) => b"array",
            _ => return None,
        }))),
        "TYPE_CHECK" => {
            let mask = parse_type_mask(ext);
            if mask == 0 {
                return None;
            }
            let bit = match a.kind() {
                Kind::Undef | Kind::Null => 1 << 1,
                Kind::Bool(false) => 1 << 2,
                Kind::Bool(true) => 1 << 3,
                Kind::Int(_) => 1 << 4,
                Kind::Float(_) => 1 << 5,
                Kind::Str(_) => 1 << 6,
                Kind::Array(_) => 1 << 7,
                Kind::Object(_) => 1 << 8,
                Kind::Resource(_) => 1 << 9,
                Kind::Reference(_) => return None,
            };
            Some(Value::Bool(mask & bit != 0))
        }
        _ => None,
    }
}

/// The `MAY_BE_*` mask a `TYPE_CHECK` line's `ext` lists.
pub(super) fn parse_type_mask(ext: &str) -> u32 {
    let s = ext.trim().trim_start_matches('(').trim_end_matches(')');
    let mut m = 0u32;
    for part in s.split(',') {
        match part.trim() {
            "null" => m |= 1 << 1,
            "false" => m |= 1 << 2,
            "true" => m |= 1 << 3,
            "long" => m |= 1 << 4,
            "double" => m |= 1 << 5,
            "string" => m |= 1 << 6,
            "array" => m |= 1 << 7,
            "object" => m |= 1 << 8,
            "resource" => m |= 1 << 9,
            _ => {}
        }
    }
    m
}

fn fold_fetch_dim(container: &Value, dim: &Value, is_list: bool) -> Option<Value> {
    let val = match (container.kind(), dim.kind()) {
        (Kind::Array(arr), Kind::Int(i)) => arr.get_int(*i).cloned()?,
        (Kind::Array(arr), Kind::Str(s)) => arr.get_sym(s.as_bytes()).cloned()?,
        (Kind::Str(s), Kind::Int(i)) if !is_list => {
            let len = i64::try_from(s.len()).ok()?;
            let idx = if *i < 0 { i.checked_add(len)? } else { *i };
            if !(0..len).contains(&idx) {
                return None;
            }
            let byte = *s.as_bytes().get(usize::try_from(idx).ok()?)?;
            Value::Str(ZStr::from(vec![byte]))
        }
        _ => return None,
    };
    is_plain_const(&val).then_some(val)
}

fn fold_isset_dim(container: &Value, dim: &Value, empty: bool, partial: bool) -> Option<bool> {
    match container.kind() {
        Kind::Array(arr) => {
            let elem = match dim.kind() {
                Kind::Int(i) => arr.get_int(*i),
                Kind::Str(s) => arr.get_sym(s.as_bytes()),
                _ => return None,
            };
            match (empty, elem) {
                (_, None) if partial => None,
                (false, elem) => Some(elem.is_some_and(|v| {
                    !v.ty_in(php_runtime::tymask::UNDEF | php_runtime::tymask::NULL)
                })),
                (true, None) => Some(true),
                (true, Some(v)) => const_truthiness(v).map(|t| !t),
            }
        }
        Kind::Str(s) => {
            let Kind::Int(i) = dim.kind() else {
                return None;
            };
            let len = i64::try_from(s.len()).ok()?;
            let idx = if *i < 0 { i.checked_add(len)? } else { *i };
            if !(0..len).contains(&idx) {
                return Some(empty);
            }
            if !empty {
                return Some(true);
            }
            let byte = *s.as_bytes().get(usize::try_from(idx).ok()?)?;
            Some(byte == b'0')
        }
        Kind::Undef | Kind::Null | Kind::Bool(_) | Kind::Int(_) | Kind::Float(_) => Some(empty),
        _ => None,
    }
}

fn fold_array_key_exists(key: &Value, array: &Value, partial: bool) -> Option<bool> {
    let Kind::Array(arr) = array.kind() else {
        return None;
    };
    let found = match key.kind() {
        Kind::Int(i) => arr.get_int(*i).is_some(),
        Kind::Str(s) => arr.get_sym(s.as_bytes()).is_some(),
        Kind::Bool(b) => arr.get_int(i64::from(*b)).is_some(),
        Kind::Float(f) if f.is_finite() && f.fract() == 0.0 => {
            if *f >= (i64::MIN as f64) && *f < 9_223_372_036_854_775_808.0 {
                #[allow(clippy::cast_possible_truncation)]
                arr.get_int(*f as i64).is_some()
            } else {
                return None;
            }
        }
        _ => return None,
    };
    if partial && !found {
        None
    } else {
        Some(found)
    }
}

fn fold_in_array(needle: &Value, haystack: &Value, strict: bool) -> Option<bool> {
    let Kind::Array(arr) = haystack.kind() else {
        return None;
    };
    if !is_plain_const(needle) {
        return None;
    }
    if strict {
        for (_, v) in arr {
            if php_runtime::ops::is_identical(needle, v).ok()? {
                return Some(true);
            }
        }
        Some(false)
    } else {
        let mut ctx = CollectingContext::new();
        for (_, v) in arr {
            if !is_plain_const(v) {
                return None;
            }
            if php_runtime::ops::is_equal(needle, v, &mut ctx).ok()? {
                return ctx.diagnostics.is_empty().then_some(true);
            }
        }
        ctx.diagnostics.is_empty().then_some(false)
    }
}

fn evaluate_pure_builtin_z(name: &[u8], args: &[&Value]) -> Option<Value> {
    if is_disabled_function(name) {
        return None;
    }
    if let ([arg], Some((id, _))) = (args, crate::special::quick_id(name)) {
        if let Some(v) = crate::special::quick_eval(id, arg) {
            return Some(v);
        }
    }
    let string = |b: Vec<u8>| Some(Value::Str(ZStr::from(b)));
    let digest = |name: &[u8], s: &ZStr| -> Vec<u8> {
        if name == b"md5" {
            php_hash::md5(s.as_bytes()).to_vec()
        } else {
            php_hash::sha1(s.as_bytes()).to_vec()
        }
    };
    match (name, php_runtime::Kinds::of(args).as_slice()) {
        (b"php_sapi_name", &[]) => Some(Value::Str(ZStr::from(&b"cli"[..]))),
        (b"strlen", &[Kind::Str(s)]) => Some(Value::Int(i64::try_from(s.len()).ok()?)),
        (b"zend_version", &[]) => Some(Value::Str(ZStr::from(crate::ZEND_VERSION.as_bytes()))),
        (b"dirname", &[Kind::Str(p)]) => {
            string(php_stdstr::transform::dirname(p.as_bytes(), 1).ok()?)
        }
        (b"dirname", &[Kind::Str(p), Kind::Int(levels)]) if *levels >= 1 => {
            string(php_stdstr::transform::dirname(p.as_bytes(), *levels).ok()?)
        }
        #[allow(clippy::cast_precision_loss)]
        (b"abs", &[Kind::Int(&i64::MIN)]) => Some(Value::Float(-(i64::MIN as f64))),
        (b"min" | b"max", _) => {
            let mut best = match args.first().map(|v| v.kind()) {
                Some(Kind::Int(i)) if args.len() >= 2 => *i,
                _ => return None,
            };
            for arg in &args[1..] {
                let Kind::Int(i) = arg.kind() else {
                    return None;
                };
                best = if name == b"min" {
                    best.min(*i)
                } else {
                    best.max(*i)
                };
            }
            Some(Value::Int(best))
        }
        (b"is_null", [_]) => Some(Value::Bool(
            args[0].ty_in(php_runtime::tymask::UNDEF | php_runtime::tymask::NULL),
        )),
        (b"is_bool", [_]) => Some(Value::Bool(args[0].ty_in(php_runtime::tymask::BOOL))),
        (b"is_int", [_]) => Some(Value::Bool(args[0].ty_in(php_runtime::tymask::LONG))),
        (b"is_float", [_]) => Some(Value::Bool(args[0].ty_in(php_runtime::tymask::DOUBLE))),
        (b"is_string", [_]) => Some(Value::Bool(args[0].ty_in(php_runtime::tymask::STRING))),
        (b"is_array", [_]) => Some(Value::Bool(args[0].ty_in(php_runtime::tymask::ARRAY))),
        (b"is_object", [_]) => Some(Value::Bool(args[0].ty_in(php_runtime::tymask::OBJECT))),
        (b"is_resource", [_]) => Some(Value::Bool(args[0].ty_in(php_runtime::tymask::RESOURCE))),
        (b"is_scalar", [_]) => Some(Value::Bool(args[0].ty_in(
            php_runtime::tymask::BOOL
                | php_runtime::tymask::LONG
                | php_runtime::tymask::DOUBLE
                | php_runtime::tymask::STRING,
        ))),
        (b"is_numeric", [_]) => Some(Value::Bool(match args[0].kind() {
            Kind::Int(_) | Kind::Float(_) => true,
            Kind::Str(s) => php_runtime::numeric::is_numeric(s.as_bytes()),
            _ => false,
        })),
        (b"boolval", [_]) => Some(Value::Bool(const_truthiness(args[0])?)),
        (b"intval", [_]) => fold_cast_ext("(long)", args[0]),
        (b"floatval", [_]) => fold_cast_ext("(double)", args[0]),
        (b"strval", [_]) => fold_cast_ext("(string)", args[0]),
        (b"chop", &[Kind::Str(s)]) => {
            let mut notices = php_stdstr::error::Notices::new();
            let r = php_stdstr::transform::trim(
                s.as_bytes(),
                None,
                php_stdstr::transform::TrimMode::Right,
                &mut notices,
            );
            notices.is_empty().then(|| Value::Str(ZStr::from(r)))
        }
        (b"md5" | b"sha1", &[Kind::Str(s)]) => {
            string(php_hash::bin2hex(&digest(name, s)).into_bytes())
        }
        (b"md5" | b"sha1", &[Kind::Str(s), Kind::Bool(raw)]) => {
            let d = digest(name, s);
            string(if *raw {
                d
            } else {
                php_hash::bin2hex(&d).into_bytes()
            })
        }
        (b"bin2hex", &[Kind::Str(s)]) => string(php_hash::bin2hex(s.as_bytes()).into_bytes()),
        (b"hex2bin", &[Kind::Str(s)]) => {
            if !s.len().is_multiple_of(2) {
                return None;
            }
            let hex_digit = |b: u8| match b {
                b'0'..=b'9' => Some(b - b'0'),
                b'a'..=b'f' => Some(b - b'a' + 10),
                b'A'..=b'F' => Some(b - b'A' + 10),
                _ => None,
            };
            let mut out = Vec::with_capacity(s.len() / 2);
            for chunk in s.as_bytes().chunks_exact(2) {
                out.push((hex_digit(chunk[0])? << 4) | hex_digit(chunk[1])?);
            }
            string(out)
        }
        (b"str_increment", &[Kind::Str(s)]) => {
            string(php_stdstr::transform::str_increment(s.as_bytes()).ok()?)
        }
        (b"str_decrement", &[Kind::Str(s)]) => {
            string(php_stdstr::transform::str_decrement(s.as_bytes()).ok()?)
        }
        (b"substr", &[Kind::Str(st), Kind::Int(offset)])
        | (b"substr", &[Kind::Str(st), Kind::Int(offset), Kind::Undef | Kind::Null]) => {
            string(php_stdstr::search::substr(st.as_bytes(), *offset, None).to_vec())
        }
        (b"substr", &[Kind::Str(st), Kind::Int(offset), Kind::Int(len)]) => {
            string(php_stdstr::search::substr(st.as_bytes(), *offset, Some(*len)).to_vec())
        }
        (b"str_repeat", &[Kind::Str(s), Kind::Int(times)]) => {
            let times = usize::try_from(*times).ok()?;
            let total = s.len().checked_mul(times)?;
            (total < 64 * 1024).then(|| Value::Str(ZStr::from(s.as_bytes().repeat(times))))
        }
        (b"intdiv", &[Kind::Int(a), Kind::Int(b)]) if *b != 0 && !(*a == i64::MIN && *b == -1) => {
            Some(Value::Int(*a / *b))
        }
        (b"pi", &[]) => Some(Value::Float(std::f64::consts::PI)),
        (b"strpos", &[Kind::Str(hay), Kind::Str(needle)]) => {
            match php_stdstr::search::strpos(hay.as_bytes(), needle.as_bytes(), 0) {
                Ok(Some(pos)) => Some(Value::Int(i64::try_from(pos).ok()?)),
                Ok(None) => Some(Value::Bool(false)),
                Err(_) => None,
            }
        }
        (b"strpos", &[Kind::Str(hay), Kind::Str(needle), Kind::Int(off)]) => {
            match php_stdstr::search::strpos(hay.as_bytes(), needle.as_bytes(), *off) {
                Ok(Some(pos)) => Some(Value::Int(i64::try_from(pos).ok()?)),
                Ok(None) => Some(Value::Bool(false)),
                Err(_) => None,
            }
        }
        (b"str_contains", &[Kind::Str(hay), Kind::Str(needle)]) => Some(Value::Bool(
            php_stdstr::search::str_contains(hay.as_bytes(), needle.as_bytes()),
        )),
        (b"str_starts_with", &[Kind::Str(hay), Kind::Str(needle)]) => Some(Value::Bool(
            php_stdstr::search::str_starts_with(hay.as_bytes(), needle.as_bytes()),
        )),
        (b"str_ends_with", &[Kind::Str(hay), Kind::Str(needle)]) => Some(Value::Bool(
            php_stdstr::search::str_ends_with(hay.as_bytes(), needle.as_bytes()),
        )),
        (b"array_key_exists", [_, _]) => {
            fold_array_key_exists(args[0], args[1], false).map(Value::Bool)
        }
        _ => None,
    }
}

fn make_qm_or_nop(res: Z, res_var: bool, val: Value) -> ZLine {
    match res {
        Z::Unused => ZLine::new("NOP"),
        r => {
            let mut l = ZLine::new("QM_ASSIGN").r(r).a(Z::Const(val));
            l.res_var = res_var;
            l
        }
    }
}

/// Pass 1 & 2: Local constant folding, branch folding, class-const folding,
/// echo normalization, array/rope folding, return-type check elision.
fn pass1_local(lines: &mut [ZLine], ctx: &ZOptCtx<'_>, level: u32) -> bool {
    let mut changed = false;
    let len = lines.len();

    for i in 0..len {
        let op = lines[i].op;
        if op == "NOP" {
            continue;
        }
        match op {
            "ADD"
            | "SUB"
            | "MUL"
            | "DIV"
            | "MOD"
            | "SL"
            | "SR"
            | "CONCAT"
            | "FAST_CONCAT"
            | "BW_OR"
            | "BW_AND"
            | "BW_XOR"
            | "POW"
            | "BOOL_XOR"
            | "IS_IDENTICAL"
            | "IS_NOT_IDENTICAL"
            | "IS_EQUAL"
            | "IS_NOT_EQUAL"
            | "IS_SMALLER"
            | "IS_SMALLER_OR_EQUAL"
            | "SPACESHIP" => {
                if let (Z::Const(a), Z::Const(b)) = (&lines[i].op1, &lines[i].op2) {
                    if let Some(v) = fold_bin_zop(op, a, b) {
                        lines[i] = make_qm_or_nop(lines[i].res.clone(), lines[i].res_var, v);
                        changed = true;
                        continue;
                    }
                }
                if matches!(op, "CONCAT" | "FAST_CONCAT") {
                    let empty_a = lines[i].op1.const_str().is_some_and(|s| s.is_empty());
                    let empty_b = lines[i].op2.const_str().is_some_and(|s| s.is_empty());
                    if empty_a {
                        let b = lines[i].op2.clone();
                        let b_var = lines[i].op2_var;
                        let r = lines[i].res.clone();
                        let r_var = lines[i].res_var;
                        let mut l = ZLine::new("CAST").r(r).x(" (string)").a(b);
                        l.op1_var = b_var;
                        l.res_var = r_var;
                        lines[i] = l;
                        changed = true;
                    } else if empty_b {
                        let a = lines[i].op1.clone();
                        let a_var = lines[i].op1_var;
                        let r = lines[i].res.clone();
                        let r_var = lines[i].res_var;
                        let mut l = ZLine::new("CAST").r(r).x(" (string)").a(a);
                        l.op1_var = a_var;
                        l.res_var = r_var;
                        lines[i] = l;
                        changed = true;
                    }
                } else if level & PASS_2 != 0 && op == "IS_IDENTICAL" {
                    let null_b = matches!(&lines[i].op2, Z::Const(v) if v.is_null());
                    let null_a = matches!(&lines[i].op1, Z::Const(v) if v.is_null());
                    if null_b || null_a {
                        let (x, x_var) = if null_b {
                            (lines[i].op1.clone(), lines[i].op1_var)
                        } else {
                            (lines[i].op2.clone(), lines[i].op2_var)
                        };
                        let r = lines[i].res.clone();
                        let mut l = ZLine::new("TYPE_CHECK").r(r).x(" (null)").a(x);
                        l.op1_var = x_var;
                        lines[i] = l;
                        changed = true;
                    }
                }
            }
            "BOOL" | "BOOL_NOT" | "BW_NOT" | "CAST" | "STRLEN" | "COUNT" | "GET_TYPE"
            | "TYPE_CHECK" => {
                if let Z::Const(a) = &lines[i].op1 {
                    if let Some(v) = fold_unary_zop(op, &lines[i].ext, a) {
                        lines[i] = make_qm_or_nop(lines[i].res.clone(), lines[i].res_var, v);
                        changed = true;
                    }
                }
            }
            "FETCH_DIM_R" | "FETCH_LIST_R" => {
                if let (Z::Const(c), Z::Const(k)) = (&lines[i].op1, &lines[i].op2) {
                    if let Some(v) = fold_fetch_dim(c, k, op == "FETCH_LIST_R") {
                        lines[i] = make_qm_or_nop(lines[i].res.clone(), lines[i].res_var, v);
                        changed = true;
                    }
                }
            }
            "ISSET_ISEMPTY_DIM_OBJ" => {
                if let (Z::Const(c), Z::Const(k)) = (&lines[i].op1, &lines[i].op2) {
                    let empty = lines[i].ext.contains("(empty)");
                    if let Some(b) = fold_isset_dim(c, k, empty, false) {
                        lines[i] =
                            make_qm_or_nop(lines[i].res.clone(), lines[i].res_var, Value::Bool(b));
                        changed = true;
                    }
                }
            }
            "ARRAY_KEY_EXISTS" => {
                if let (Z::Const(k), Z::Const(a)) = (&lines[i].op1, &lines[i].op2) {
                    if let Some(b) = fold_array_key_exists(k, a, false) {
                        lines[i] =
                            make_qm_or_nop(lines[i].res.clone(), lines[i].res_var, Value::Bool(b));
                        changed = true;
                    }
                }
            }
            "IN_ARRAY" => {
                if let (Z::Const(n), Z::Const(h)) = (&lines[i].op1, &lines[i].op2) {
                    let strict = lines[i].ext.trim() == "1";
                    if let Some(b) = fold_in_array(n, h, strict) {
                        lines[i] =
                            make_qm_or_nop(lines[i].res.clone(), lines[i].res_var, Value::Bool(b));
                        changed = true;
                    }
                }
            }
            "FETCH_CLASS_CONSTANT" => {
                if let Some(cname) = lines[i].op2.const_str().map(|s| s.as_bytes().to_vec()) {
                    let named = match &lines[i].op1 {
                        Z::Const(v) => v.as_str().map(|s| s.as_bytes().to_vec()),
                        _ => None,
                    };
                    let spec = match &lines[i].op1 {
                        Z::Text(t) if t.contains("(self)") => Some(ClassConstRef::SelfClass),
                        Z::Text(t) if t.contains("(parent)") => Some(ClassConstRef::Parent),
                        Z::Text(t) if t.contains("(static)") => Some(ClassConstRef::Static),
                        Z::Const(_) => named.as_deref().map(ClassConstRef::Named),
                        _ => None,
                    };
                    if let Some(spec) = spec {
                        if let Some(cc) = ctx.res.class_const(ctx.scope, spec, &cname) {
                            if !cc.is_prototype {
                                if let Some(val) = cc.value {
                                    lines[i] =
                                        make_qm_or_nop(lines[i].res.clone(), lines[i].res_var, val);
                                    changed = true;
                                } else if let Some(ty) = cc.ty {
                                    if lines[i].ret != Some(ty) {
                                        lines[i].ret = Some(ty);
                                        changed = true;
                                    }
                                }
                            } else if let Some(ty) = cc.ty {
                                if lines[i].ret != Some(ty) {
                                    lines[i].ret = Some(ty);
                                    changed = true;
                                }
                            }
                        }
                    }
                }
            }
            "VERIFY_RETURN_TYPE" => {
                // Only elide when `res` is Unused (an inlined call's literal
                // keeps `T = VERIFY_RETURN_TYPE <literal>`, `type_inference_final_class`).
                if matches!(lines[i].res, Z::Unused) {
                    if let Z::Const(c) = &lines[i].op1 {
                        if let Some(rt) = &ctx.func.return_type {
                            use crate::types::mask as m;
                            let mixed = rt.classes.is_empty()
                                && rt.intersections.is_empty()
                                && rt.mask & m::ANY == m::ANY;
                            let bit = value_type_mask(c);
                            if mixed || (bit != 0 && rt.mask & bit != 0) {
                                lines[i] = ZLine::new("NOP");
                                changed = true;
                            }
                        }
                    }
                }
            }
            "JMP_SET" => {
                if let (Z::Const(c), Z::ZLabel(_target)) = (&lines[i].op1, &lines[i].op2) {
                    if let Some(false) = const_truthiness(c) {
                        lines[i] = ZLine::new("NOP");
                        changed = true;
                    }
                }
            }
            "JMP_NULL" => {
                if let (Z::Const(c), Z::ZLabel(target)) = (&lines[i].op1, &lines[i].op2) {
                    if c.is_null() {
                        let tgt = (*target as usize).min(len);
                        if tgt > i {
                            // Inspect the final op before `tgt` to see whether
                            // this nullsafe chain is in `isset()` / `empty()`.
                            let last_in = (i + 1..tgt).rev().find(|&k| lines[k].op != "NOP");
                            let val = match last_in.map(|k| (lines[k].op, lines[k].ext.as_str())) {
                                Some((op, ext))
                                    if op.starts_with("ISSET_ISEMPTY_")
                                        && ext.contains("(empty)") =>
                                {
                                    Value::Bool(true)
                                }
                                Some((op, _)) if op.starts_with("ISSET_ISEMPTY_") => {
                                    Value::Bool(false)
                                }
                                _ => Value::Null,
                            };
                            let dst = lines[i].res.clone();
                            let dst_var = lines[i].res_var;
                            for k in (i + 1)..tgt {
                                lines[k] = ZLine::new("NOP");
                            }
                            lines[i] = make_qm_or_nop(dst, dst_var, val);
                            changed = true;
                        }
                    }
                }
            }
            "YIELD_FROM" => {
                if let Z::Const(v) = &lines[i].op1 {
                    if let Kind::Array(a) = v.kind() {
                        if a.is_empty() {
                            lines[i] =
                                make_qm_or_nop(lines[i].res.clone(), lines[i].res_var, Value::Null);
                            changed = true;
                        }
                    }
                }
            }
            "FE_RESET_RW" => {
                if let (Z::Const(v), Z::ZLabel(target)) = (&lines[i].op1, &lines[i].op2) {
                    if let Kind::Array(a) = v.kind() {
                        if a.is_empty() {
                            let tgt = (*target as usize).min(len);
                            if tgt > i + 1 {
                                let mut any = false;
                                for k in (i + 1)..tgt {
                                    if lines[k].op != "NOP" {
                                        lines[k] = ZLine::new("NOP");
                                        any = true;
                                    }
                                }
                                if any {
                                    changed = true;
                                }
                            }
                        }
                    }
                }
            }
            "JMPZ" => {
                if let (Z::Const(c), Z::ZLabel(target)) = (&lines[i].op1, &lines[i].op2) {
                    if let Some(t) = const_truthiness(c) {
                        let pre = std::mem::take(&mut lines[i].pre);
                        lines[i] = if t {
                            ZLine::new("NOP")
                        } else {
                            ZLine::new("JMP").a(Z::ZLabel(*target))
                        };
                        lines[i].pre = pre;
                        changed = true;
                    }
                } else if let Z::ZLabel(t) = lines[i].op2 {
                    let resolved = follow_jumps(lines, t as usize);
                    if resolved != t as usize {
                        lines[i].op2 = Z::ZLabel(u32::try_from(resolved).unwrap_or(t));
                        changed = true;
                    }
                }
            }
            "JMPNZ" => {
                if let (Z::Const(c), Z::ZLabel(target)) = (&lines[i].op1, &lines[i].op2) {
                    if let Some(t) = const_truthiness(c) {
                        let pre = std::mem::take(&mut lines[i].pre);
                        lines[i] = if t {
                            ZLine::new("JMP").a(Z::ZLabel(*target))
                        } else {
                            ZLine::new("NOP")
                        };
                        lines[i].pre = pre;
                        changed = true;
                    }
                } else if let Z::ZLabel(t) = lines[i].op2 {
                    let resolved = follow_jumps(lines, t as usize);
                    if resolved != t as usize {
                        lines[i].op2 = Z::ZLabel(u32::try_from(resolved).unwrap_or(t));
                        changed = true;
                    }
                }
            }
            "JMPZ_EX" => {
                if let (Z::Const(c), Z::ZLabel(target)) = (&lines[i].op1, &lines[i].op2) {
                    if let Some(t) = const_truthiness(c) {
                        if t {
                            lines[i] = ZLine::new("NOP");
                        } else {
                            // Sets result to false and jumps — keep as QM_ASSIGN if needed,
                            // or if target doesn't read res, JMP.
                            let _ = target;
                        }
                        if t {
                            changed = true;
                        }
                    }
                }
            }
            "JMPNZ_EX" => {
                if let (Z::Const(c), Z::ZLabel(_)) = (&lines[i].op1, &lines[i].op2) {
                    if let Some(false) = const_truthiness(c) {
                        lines[i] = ZLine::new("NOP");
                        changed = true;
                    }
                }
            }
            "COALESCE" => {
                if let (Z::Const(c), Z::ZLabel(target)) = (&lines[i].op1, &lines[i].op2) {
                    if c.is_null() {
                        lines[i] = ZLine::new("NOP");
                        changed = true;
                    } else if lines[i].res.tmp().is_none() {
                        lines[i] = ZLine::new("JMP").a(Z::ZLabel(*target));
                        changed = true;
                    }
                }
            }
            "SWITCH_LONG" | "SWITCH_STRING" | "MATCH" => {
                if let Z::Const(c) = &lines[i].op1 {
                    let matched = lines[i].jt.as_ref().and_then(|jt| {
                        jt.iter().find_map(|(k, tgt)| {
                            let hit = match (op, c.kind(), k.kind()) {
                                ("SWITCH_LONG" | "MATCH", Kind::Int(a), Kind::Int(b)) => a == b,
                                ("SWITCH_STRING" | "MATCH", Kind::Str(a), Kind::Str(b)) => {
                                    a.as_bytes() == b.as_bytes()
                                }
                                _ => false,
                            };
                            hit.then(|| tgt.clone())
                        })
                    });
                    let chosen = match (op, matched, &lines[i].ext_jmp) {
                        (_, Some(t), _) => Some(t),
                        ("SWITCH_LONG", None, Some(def)) if matches!(c.kind(), Kind::Int(_)) => {
                            Some(def.clone())
                        }
                        ("SWITCH_STRING", None, Some(def)) if matches!(c.kind(), Kind::Str(_)) => {
                            Some(def.clone())
                        }
                        ("MATCH", None, Some(def)) => Some(def.clone()),
                        _ => None,
                    };
                    if let Some(tgt) = chosen {
                        lines[i] = ZLine::new("JMP").a(tgt);
                        changed = true;
                    }
                }
            }
            "INIT_ARRAY" => {
                // Fold constant INIT_ARRAY (+ contiguous ADD_ARRAY_ELEMENT / ADD_ARRAY_UNPACK)
                if let Some(arr_t) = lines[i].res.tmp() {
                    changed |= try_fold_const_array(lines, i, arr_t);
                }
            }
            "ROPE_INIT" => {
                if let Some(rope_t) = lines[i].res.tmp() {
                    changed |= try_fold_const_rope(lines, i, rope_t);
                }
            }
            _ => {}
        }
    }
    changed
}

fn try_fold_const_array(lines: &mut [ZLine], start: usize, arr_t: u32) -> bool {
    if lines[start].ext.contains("(ref)") {
        return false;
    }
    let mut arr = ZArray::new();
    let mut ops_used = vec![start];
    match (&lines[start].op1, &lines[start].op2) {
        (Z::Unused, _) => {}
        (Z::Const(v), Z::Text(t)) if t == "NEXT" => {
            if !is_plain_const(v) {
                return false;
            }
            let _ = arr.make_mut().push(v.clone());
        }
        (Z::Const(v), Z::Const(k)) => {
            if !is_plain_const(v) || !insert_const_array_elem(&mut arr, k, v) {
                return false;
            }
        }
        _ => return false,
    }
    let mut last_idx = start;
    let mut j = start + 1;
    while j < lines.len() {
        let l = &lines[j];
        if l.op == "NOP" {
            j += 1;
            continue;
        }
        if l.op == "ADD_ARRAY_ELEMENT" && l.res.tmp() == Some(arr_t) && !l.ext.contains("(ref)") {
            match (&l.op1, &l.op2) {
                (Z::Const(v), Z::Text(t)) if t == "NEXT" => {
                    if !is_plain_const(v) {
                        return false;
                    }
                    let _ = arr.make_mut().push(v.clone());
                }
                (Z::Const(v), Z::Const(k)) => {
                    if !is_plain_const(v) || !insert_const_array_elem(&mut arr, k, v) {
                        return false;
                    }
                }
                _ => return false,
            }
            ops_used.push(j);
            last_idx = j;
            j += 1;
            continue;
        }
        if l.op == "ADD_ARRAY_UNPACK" && l.res.tmp() == Some(arr_t) {
            if let Z::Const(v) = &l.op1 {
                if let Kind::Array(src) = v.kind() {
                    let h = arr.make_mut();
                    for (k, ev) in src {
                        if !is_plain_const(ev) {
                            return false;
                        }
                        match k.kind() {
                            php_runtime::KeyRef::Int(_) => {
                                if h.push(ev.clone()).is_err() {
                                    return false;
                                }
                            }
                            php_runtime::KeyRef::Str(s) => {
                                h.insert(ArrayKey::Str(s.clone()), ev.clone());
                            }
                        }
                    }
                    ops_used.push(j);
                    last_idx = j;
                    j += 1;
                    continue;
                }
            }
            return false;
        }
        // Make sure no later instruction mutates arr_t.
        if l.res.tmp() == Some(arr_t) {
            return false;
        }
        break;
    }
    // Check that no jump targets land strictly inside ops_used (other than start).
    for l in lines.iter() {
        for tgt in l.targets() {
            if let Z::ZLabel(t) = tgt {
                let tu = *t as usize;
                if tu > start && tu <= last_idx {
                    return false;
                }
            }
        }
    }
    // Verify no later ADD_ARRAY_ELEMENT/UNPACK references arr_t.
    for l in &lines[last_idx + 1..] {
        if matches!(l.op, "ADD_ARRAY_ELEMENT" | "ADD_ARRAY_UNPACK") && l.res.tmp() == Some(arr_t) {
            return false;
        }
    }
    for &idx in &ops_used[..ops_used.len() - 1] {
        lines[idx] = ZLine::new("NOP");
    }
    lines[last_idx] = ZLine::new("QM_ASSIGN")
        .t(arr_t)
        .a(Z::Const(Value::Array(arr)));
    true
}

fn insert_const_array_elem(arr: &mut ZArray, k: &Value, v: &Value) -> bool {
    match k.kind() {
        Kind::Int(i) => {
            arr.make_mut().insert(ArrayKey::Int(*i), v.clone());
            true
        }
        Kind::Str(s) => {
            arr.make_mut().insert(ArrayKey::from_zstr(s), v.clone());
            true
        }
        Kind::Bool(b) => {
            arr.make_mut()
                .insert(ArrayKey::Int(i64::from(*b)), v.clone());
            true
        }
        Kind::Null | Kind::Undef => {
            arr.make_mut()
                .insert(ArrayKey::Str(ZStr::empty()), v.clone());
            true
        }
        _ => false,
    }
}

fn try_fold_const_rope(lines: &mut [ZLine], start: usize, rope_t: u32) -> bool {
    let mut parts: Vec<Vec<u8>> = Vec::new();
    let Z::Const(v0) = &lines[start].op2 else {
        return false;
    };
    let Some(s0) = fold_cast_ext("(string)", v0).and_then(|v| v.as_str().cloned()) else {
        return false;
    };
    parts.push(s0.as_bytes().to_vec());
    let mut ops_used = vec![start];
    let mut j = start + 1;
    while j < lines.len() {
        let l = &lines[j];
        if l.op == "NOP" {
            j += 1;
            continue;
        }
        if l.op == "ROPE_ADD" && l.op1.tmp() == Some(rope_t) {
            let Z::Const(v) = &l.op2 else {
                return false;
            };
            let Some(s) = fold_cast_ext("(string)", v).and_then(|v| v.as_str().cloned()) else {
                return false;
            };
            parts.push(s.as_bytes().to_vec());
            ops_used.push(j);
            j += 1;
            continue;
        }
        if l.op == "ROPE_END" && l.op1.tmp() == Some(rope_t) {
            let Z::Const(v) = &l.op2 else {
                return false;
            };
            let Some(s) = fold_cast_ext("(string)", v).and_then(|v| v.as_str().cloned()) else {
                return false;
            };
            parts.push(s.as_bytes().to_vec());
            let dst = l.res.clone();
            let dst_var = l.res_var;
            let mut joined = Vec::new();
            for p in parts {
                joined.extend_from_slice(&p);
            }
            for &idx in &ops_used {
                lines[idx] = ZLine::new("NOP");
            }
            lines[j] = make_qm_or_nop(dst, dst_var, Value::Str(ZStr::from(joined)));
            return true;
        }
        return false;
    }
    false
}

/// Pass 4: upgrade `INIT_FCALL_BY_NAME` / `INIT_NS_FCALL_BY_NAME` -> `INIT_FCALL`,
/// `INIT_STATIC_METHOD_CALL`, `NEW` named params, `FRAMELESS_ICALL_3(in_array)` ->
/// `IN_ARRAY`, and `DO_FCALL_BY_NAME`/`DO_FCALL` -> `DO_ICALL`/`DO_UCALL` when
/// the callee is known, respecting `#[\NoDiscard]`.
fn optimize_calls(lines: &mut [ZLine], ctx: &ZOptCtx<'_>) -> bool {
    let mut changed = false;
    let len = lines.len();
    for i in 0..len {
        // GH-18050: `FRAMELESS_ICALL_2/3(in_array)` with constant array (& optional
        // constant bool strict flag) becomes `IN_ARRAY 0|1 needle array`.
        if lines[i].op == "FRAMELESS_ICALL_2"
            && lines[i].suffix == "(in_array)"
            && lines[i].op2.const_array().is_some()
        {
            lines[i].op = "IN_ARRAY";
            lines[i].suffix.clear();
            lines[i].ext = " 0".to_string();
            changed = true;
            continue;
        }
        if lines[i].op == "FRAMELESS_ICALL_3" && lines[i].suffix == "(in_array)" {
            if let Some(j) = (i + 1..len).find(|&k| lines[k].op != "NOP") {
                if lines[j].op == "OP_DATA" && lines[i].op2.const_array().is_some() {
                    if let Z::Const(v) = &lines[j].op1 {
                        if let Some(strict) = v.as_bool() {
                            lines[i].op = "IN_ARRAY";
                            lines[i].suffix.clear();
                            lines[i].ext = format!(" {}", u32::from(strict));
                            lines[j] = ZLine::new("NOP");
                            changed = true;
                            continue;
                        }
                    }
                }
            }
        }

        // `INIT_STATIC_METHOD_CALL`: specialize known script methods & resolve named params.
        if lines[i].op == "INIT_STATIC_METHOD_CALL" {
            let class_lc = match &lines[i].op1 {
                Z::Text(t) if t.contains("(self)") => ctx.scope.map(|s| s.to_vec()),
                Z::Const(v) => v.as_str().map(|s| s.as_bytes().to_ascii_lowercase()),
                _ => None,
            };
            if let (Some(clc), Some(m)) = (class_lc, lines[i].op2.const_str()) {
                let mlc = m.as_bytes().to_ascii_lowercase();
                if let Some((known, _, _)) = ctx.res.method_known_pub(&clc, &mlc) {
                    if let Some((call_idx, send_indices, check_undef)) =
                        find_matching_do_call_ex(lines, i)
                    {
                        changed |= resolve_named_sends(
                            lines,
                            i,
                            &send_indices,
                            check_undef,
                            &known.info,
                            &known.info.param_names,
                        );
                        changed |= specialize_sends(lines, &send_indices, &known.info);
                        changed |= user_call_op(lines, i, call_idx, &known, known.user);
                    }
                }
            }
            continue;
        }

        // `INIT_METHOD_CALL` on `$this` (`zend_optimizer_get_called_func`):
        // the method the scope's class declares, a prototype unless it or
        // the class is final (sends and the call op follow it all the
        // same); a private one only from its own class. Not in a trait.
        if lines[i].op == "INIT_METHOD_CALL"
            && matches!(&lines[i].op1, Z::Text(t) if t == "THIS")
            && !ctx.func.is_closure()
        {
            let Some(sc) = ctx.scope else { continue };
            let Some(m) = lines[i].op2.const_str() else {
                continue;
            };
            let mlc = m.as_bytes().to_ascii_lowercase();
            let Some((known, mflags, cflags)) = ctx.res.method_known_pub(sc, &mlc) else {
                continue;
            };
            if cflags & crate::class::cflags::TRAIT != 0 {
                continue;
            }
            if let Some((call_idx, send_indices, check_undef)) = find_matching_do_call_ex(lines, i)
            {
                changed |= resolve_named_sends(
                    lines,
                    i,
                    &send_indices,
                    check_undef,
                    &known.info,
                    &known.info.param_names,
                );
                changed |= specialize_sends(lines, &send_indices, &known.info);
                let proto = super::lower_zend::is_prototype(mflags, cflags);
                let mut known = known;
                known.ret = super::lower_zend::prototype_ret(known.ret, proto);
                let callee = known.user.filter(|_| !proto);
                changed |= user_call_op(lines, i, call_idx, &known, callee);
            }
            continue;
        }

        // `NEW`: resolve named constructor parameters for a known user class
        // (`zend_optimizer_get_called_func`: `ce->type == ZEND_USER_CLASS`).
        if lines[i].op == "NEW" {
            let class_lc = match &lines[i].op1 {
                Z::Text(t) if t.contains("(self)") => ctx.scope.map(|s| s.to_vec()),
                Z::Const(v) => v.as_str().map(|s| s.as_bytes().to_ascii_lowercase()),
                _ => None,
            };
            if let Some(clc) = class_lc {
                let ctor = ctx
                    .res
                    .method_known_pub(&clc, b"__construct")
                    .map(|(k, _, _)| {
                        let names: Vec<ZStr> = k.info.param_names.to_vec();
                        (k.info, names)
                    });
                if let Some((info, names)) = ctor {
                    if let Some((_, send_indices, check_undef)) = find_matching_do_call_ex(lines, i)
                    {
                        changed |= resolve_named_sends(
                            lines,
                            i,
                            &send_indices,
                            check_undef,
                            &info,
                            &names,
                        );
                        changed |= specialize_sends(lines, &send_indices, &info);
                    }
                }
            }
            continue;
        }

        let (init_op, name_lc) = match lines[i].op {
            "INIT_FCALL" | "INIT_FCALL_BY_NAME" | "INIT_NS_FCALL_BY_NAME" => {
                let Some(s) = lines[i].op2.const_str() else {
                    continue;
                };
                (lines[i].op, s.as_bytes().to_ascii_lowercase())
            }
            _ => continue,
        };
        let Some(known) = ctx.res.function_pub(&name_lc, u32::MAX) else {
            continue;
        };
        // Find the matching DO_*CALL (tracking nested calls).
        let Some((call_idx, send_indices, check_undef)) = find_matching_do_call_ex(lines, i) else {
            continue;
        };
        let is_deprecated = known.flags & flags::DEPRECATED != 0;
        let is_nodiscard = known.flags & flags::NODISCARD != 0;
        let res_used = !matches!(lines[call_idx].res, Z::Unused);
        let can_specialize_do = !is_deprecated && (!is_nodiscard || res_used);

        // Upgrade INIT_FCALL_BY_NAME -> INIT_FCALL (when not NS fallback, or when known global).
        if init_op == "INIT_FCALL_BY_NAME" {
            let n: u32 = lines[i].ext.trim().parse().unwrap_or(0);
            lines[i].op = "INIT_FCALL";
            lines[i].op1 = Z::Num(0);
            lines[i].op2 = Z::Const(Value::Str(ZStr::from(name_lc.clone())));
            lines[i].stack = Some(match known.user {
                Some(u) => StackOf::User(u, n),
                None => StackOf::Internal(n),
            });
            changed = true;
        }
        // Upgrade SEND_*_EX -> SEND_* when positional arg mode is known.
        if lines[i].op == "INIT_FCALL" {
            let pnames: Vec<ZStr> = if !known.info.param_names.is_empty() {
                known.info.param_names.to_vec()
            } else {
                ctx.res.table.param_names(&name_lc).unwrap_or_default()
            };
            changed |=
                resolve_named_sends(lines, i, &send_indices, check_undef, &known.info, &pnames);
            changed |= specialize_sends(lines, &send_indices, &known.info);
        }
        if lines[i].op == "INIT_FCALL" && can_specialize_do {
            let target_do = if known.user.is_some() || !known.info.internal {
                "DO_UCALL"
            } else {
                "DO_ICALL"
            };
            if lines[call_idx].op == "DO_FCALL_BY_NAME" || lines[call_idx].op == "DO_FCALL" {
                lines[call_idx].op = target_do;
                lines[call_idx].ret = Some(known.ret);
                lines[call_idx].callee = known.user;
                changed = true;
            }
        }
    }
    changed
}

/// `zend_get_call_op` for a known user method (`INIT_METHOD_CALL`,
/// `INIT_STATIC_METHOD_CALL`), now that pass 4 knows whether the result is
/// used: `DO_UCALL`, or `DO_FCALL_BY_NAME` for a deprecated method or a
/// `#[\NoDiscard]` one whose result is dropped. The call's result has the
/// method's declared type, and `callee` is its [`ZLine::callee`].
fn user_call_op(
    lines: &mut [ZLine],
    init: usize,
    call_idx: usize,
    known: &Known,
    callee: Option<usize>,
) -> bool {
    if !matches!(
        lines[call_idx].op,
        "DO_FCALL" | "DO_FCALL_BY_NAME" | "DO_UCALL"
    ) || lines[init].ext.trim().parse::<u32>().is_err()
    {
        return false;
    }
    let res_used = !matches!(lines[call_idx].res, Z::Unused);
    let by_name =
        known.flags & flags::DEPRECATED != 0 || (known.flags & flags::NODISCARD != 0 && !res_used);
    let op = if by_name {
        "DO_FCALL_BY_NAME"
    } else {
        "DO_UCALL"
    };
    let l = &mut lines[call_idx];
    if l.op == op && l.ret == Some(known.ret) && l.callee == callee {
        return false;
    }
    l.op = op;
    l.ret = Some(known.ret);
    l.callee = callee;
    true
}

fn resolve_named_sends(
    lines: &mut [ZLine],
    init_idx: usize,
    send_indices: &[usize],
    check_undef: Option<usize>,
    info: &crate::compiler::FunctionInfo,
    param_names: &[ZStr],
) -> bool {
    if param_names.is_empty() || send_indices.is_empty() {
        return false;
    }
    let has_named = send_indices
        .iter()
        .any(|&si| lines[si].op2.const_str().is_some());
    if !has_named {
        return false;
    }
    let mut positions = Vec::with_capacity(send_indices.len());
    for (idx, &si) in send_indices.iter().enumerate() {
        if let Some(s) = lines[si].op2.const_str() {
            let Some(pos) = param_names
                .iter()
                .position(|p| p.as_bytes() == s.as_bytes())
            else {
                return false;
            };
            positions.push(pos);
        } else if let Z::Num(n) = lines[si].op2 {
            if n == 0 {
                return false;
            }
            positions.push(n as usize - 1);
        } else {
            return false;
        }
        // Only rewrite when resolved positions are contiguous 0..k with no gaps.
        if positions[idx] != idx {
            return false;
        }
    }
    let total = u32::try_from(send_indices.len()).unwrap_or(0);
    if total < info.required {
        return false;
    }
    for (&si, &pos) in send_indices.iter().zip(&positions) {
        lines[si].op2 = Z::Num(u32::try_from(pos + 1).unwrap_or(1));
    }
    lines[init_idx].ext = format!(" {total}");
    if let Some(cu) = check_undef {
        lines[cu] = ZLine::new("NOP");
    }
    true
}

fn specialize_sends(
    lines: &mut [ZLine],
    send_indices: &[usize],
    info: &crate::compiler::FunctionInfo,
) -> bool {
    let mut changed = false;
    for &si in send_indices {
        if let Z::Num(argn) = lines[si].op2 {
            if argn >= 1 {
                let by_ref = info.sends_by_ref(argn as usize - 1);
                let new_op = match (lines[si].op, by_ref) {
                    ("SEND_VAL_EX", false) => Some("SEND_VAL"),
                    ("SEND_VAR_EX", false) => Some("SEND_VAR"),
                    ("SEND_VAR_EX", true) => Some("SEND_REF"),
                    ("SEND_VAR_NO_REF_EX", false) => Some("SEND_VAL"),
                    ("SEND_VAR_NO_REF_EX", true) => Some("SEND_VAR_NO_REF"),
                    _ => None,
                };
                if let Some(op) = new_op {
                    lines[si].op = op;
                    changed = true;
                }
            }
        }
    }
    changed
}

fn find_matching_do_call_ex(
    lines: &[ZLine],
    init_idx: usize,
) -> Option<(usize, Vec<usize>, Option<usize>)> {
    let mut depth = 0usize;
    let mut sends = Vec::new();
    let mut check_undef = None;
    for j in (init_idx + 1)..lines.len() {
        let op = lines[j].op;
        if op == "NOP" {
            continue;
        }
        if matches!(
            op,
            "JMP"
                | "JMPZ"
                | "JMPNZ"
                | "RETURN"
                | "RETURN_BY_REF"
                | "GENERATOR_RETURN"
                | "THROW"
                | "EXIT"
                | "MATCH"
                | "SWITCH_LONG"
                | "SWITCH_STRING"
        ) {
            return None;
        }
        if is_init_call_op(op) {
            depth += 1;
        } else if is_end_call_op(op) {
            if depth == 0 {
                return Some((j, sends, check_undef));
            }
            depth -= 1;
        } else if depth == 0 {
            if op.starts_with("SEND_") {
                sends.push(j);
            } else if op == "CHECK_UNDEF_ARGS" {
                check_undef = Some(j);
            }
        }
    }
    None
}

fn is_init_call_op(op: &str) -> bool {
    matches!(
        op,
        "INIT_FCALL"
            | "INIT_FCALL_BY_NAME"
            | "INIT_NS_FCALL_BY_NAME"
            | "INIT_METHOD_CALL"
            | "INIT_STATIC_METHOD_CALL"
            | "INIT_DYNAMIC_CALL"
            | "INIT_USER_CALL"
            | "INIT_PARENT_PROPERTY_HOOK_CALL"
            | "NEW"
    )
}

fn is_end_call_op(op: &str) -> bool {
    matches!(
        op,
        "DO_FCALL"
            | "DO_ICALL"
            | "DO_UCALL"
            | "DO_FCALL_BY_NAME"
            | "CALLABLE_CONVERT"
            | "CALLABLE_CONVERT_PARTIAL"
    )
}

/// Folds `FRAMELESS_ICALL_0..3` and pure `INIT_FCALL` + `SEND_VAL`s + `DO_ICALL`
/// when all arguments are constants.
fn fold_pure_calls(lines: &mut [ZLine]) -> bool {
    let mut changed = false;
    let len = lines.len();
    for i in 0..len {
        let op = lines[i].op;
        match op {
            "FRAMELESS_ICALL_0" | "FRAMELESS_ICALL_1" | "FRAMELESS_ICALL_2"
            | "FRAMELESS_ICALL_3" => {
                let fname = lines[i]
                    .suffix
                    .trim_start_matches('(')
                    .trim_end_matches(')')
                    .as_bytes()
                    .to_ascii_lowercase();
                let mut args: Vec<Value> = Vec::new();
                let mut ok = true;
                let arity = match op {
                    "FRAMELESS_ICALL_0" => 0,
                    "FRAMELESS_ICALL_1" => 1,
                    "FRAMELESS_ICALL_2" => 2,
                    _ => 3,
                };
                if arity >= 1 {
                    if let Z::Const(v) = &lines[i].op1 {
                        args.push(v.clone());
                    } else {
                        ok = false;
                    }
                }
                if arity >= 2 {
                    if let Z::Const(v) = &lines[i].op2 {
                        args.push(v.clone());
                    } else {
                        ok = false;
                    }
                }
                let mut op_data_idx = None;
                if arity == 3 {
                    if let Some(j) = (i + 1..len).find(|&k| lines[k].op != "NOP") {
                        if lines[j].op == "OP_DATA" {
                            if let Z::Const(v) = &lines[j].op1 {
                                args.push(v.clone());
                                op_data_idx = Some(j);
                            } else {
                                ok = false;
                            }
                        } else {
                            ok = false;
                        }
                    } else {
                        ok = false;
                    }
                }
                if ok {
                    let refs: Vec<&Value> = args.iter().collect();
                    if let Some(val) = evaluate_pure_builtin_z(&fname, &refs) {
                        lines[i] = make_qm_or_nop(lines[i].res.clone(), lines[i].res_var, val);
                        if let Some(od) = op_data_idx {
                            lines[od] = ZLine::new("NOP");
                        }
                        changed = true;
                    }
                }
            }
            "INIT_FCALL" => {
                let Some(fname) = lines[i]
                    .op2
                    .const_str()
                    .map(|s| s.as_bytes().to_ascii_lowercase())
                else {
                    continue;
                };
                if fname.contains(&b'\\') {
                    continue;
                }
                let mut args = Vec::new();
                let mut sends = Vec::new();
                let mut call_idx = None;
                let mut ok = true;
                for j in (i + 1)..len {
                    match lines[j].op {
                        "NOP" => {}
                        "SEND_VAL" | "SEND_VAL_EX" => {
                            if let (Z::Const(v), Z::Num(_)) = (&lines[j].op1, &lines[j].op2) {
                                args.push(v.clone());
                                sends.push(j);
                            } else {
                                ok = false;
                                break;
                            }
                        }
                        "DO_ICALL" | "DO_FCALL" | "DO_FCALL_BY_NAME" => {
                            call_idx = Some(j);
                            break;
                        }
                        _ => {
                            ok = false;
                            break;
                        }
                    }
                }
                if ok {
                    if let Some(ci) = call_idx {
                        let refs: Vec<&Value> = args.iter().collect();
                        if let Some(val) = evaluate_pure_builtin_z(&fname, &refs) {
                            lines[i] = ZLine::new("NOP");
                            for s in sends {
                                lines[s] = ZLine::new("NOP");
                            }
                            lines[ci] =
                                make_qm_or_nop(lines[ci].res.clone(), lines[ci].res_var, val);
                            changed = true;
                        }
                    }
                }
            }
            _ => {}
        }
    }
    changed
}

/// Pass 16: inline calls to user functions (including preloaded ones) and
/// final-class methods that return a single literal (`zend_try_inline_call`).
fn inline_literal_calls(lines: &mut [ZLine], ctx: &ZOptCtx<'_>) -> bool {
    let mut changed = false;
    let len = lines.len();
    for i in 0..len {
        let (callee_rc, static_call): (Fun, bool) = match lines[i].op {
            "INIT_FCALL" | "INIT_FCALL_BY_NAME" => {
                let Some(s) = lines[i].op2.const_str() else {
                    continue;
                };
                let lc = s.as_bytes().to_ascii_lowercase();
                let user = ctx
                    .res
                    .function_pub(&lc, u32::MAX)
                    .and_then(|k| k.user)
                    .and_then(|u| ctx.res.funcs.get(u).cloned())
                    .or_else(|| ctx.res.table.preloaded(&lc));
                let Some(f) = user else { continue };
                (f, false)
            }
            "INIT_METHOD_CALL" => {
                let is_this = matches!(&lines[i].op1, Z::Text(t) if t == "THIS");
                // A closure's op array has no `scope` while it is optimized.
                if !is_this || ctx.func.is_closure() {
                    continue;
                }
                let Some(sc) = ctx.scope else { continue };
                let Some(m) = lines[i].op2.const_str() else {
                    continue;
                };
                let mlc = m.as_bytes().to_ascii_lowercase();
                let Some((u, mflags, cflags)) = ctx.res.method_inline_pub(sc, &mlc) else {
                    continue;
                };
                let final_or_priv = (cflags & crate::class::cflags::FINAL != 0)
                    || (mflags & (flags::FINAL | flags::PRIVATE) != 0);
                if !final_or_priv {
                    continue;
                }
                let Some(f) = ctx.res.funcs.get(u).cloned() else {
                    continue;
                };
                (f, false)
            }
            "INIT_STATIC_METHOD_CALL" => {
                let class_lc = match &lines[i].op1 {
                    Z::Text(t) if t.contains("(self)") => ctx.scope.map(|s| s.to_vec()),
                    Z::Const(v) => v.as_str().map(|s| s.as_bytes().to_ascii_lowercase()),
                    _ => None,
                };
                let Some(clc) = class_lc else { continue };
                let Some(m) = lines[i].op2.const_str() else {
                    continue;
                };
                let mlc = m.as_bytes().to_ascii_lowercase();
                let Some((u, _, _)) = ctx.res.method_inline_pub(&clc, &mlc) else {
                    continue;
                };
                let Some(f) = ctx.res.funcs.get(u).cloned() else {
                    continue;
                };
                (f, true)
            }
            _ => continue,
        };
        // The call's own sends (`zend_delete_call_instructions` walks back
        // over nested calls); positional ones that pass 4 specialized.
        let Some((ci, sends, None)) = find_matching_do_call_ex(lines, i) else {
            continue;
        };
        if !matches!(lines[ci].op, "DO_UCALL" | "DO_FCALL" | "DO_FCALL_BY_NAME")
            || !sends.iter().all(|&j| {
                matches!(&lines[j].op2, Z::Num(_))
                    && match lines[j].op {
                        "SEND_VAL" | "SEND_VAR" => true,
                        "SEND_VAL_EX" => matches!(&lines[j].op1, Z::Const(_)),
                        _ => false,
                    }
            })
        {
            continue;
        }
        let res_used = !matches!(lines[ci].res, Z::Unused);
        let sent = u32::try_from(sends.len()).unwrap_or(0);
        if let Some(val) = literal_return_value_zend(&callee_rc, sent, static_call, res_used) {
            lines[i] = ZLine::new("NOP");
            // `zend_optimizer_convert_to_free_op1`: a variable sent is
            // checked (`CHECK_VAR`), a temporary freed, a literal dropped.
            for s in sends {
                let arg = lines[s].op1.clone();
                let arg_var = lines[s].op1_var;
                lines[s] = match arg {
                    Z::Cv(_) => ZLine::new("CHECK_VAR").a(arg),
                    Z::Tmp(_) => {
                        let mut f = ZLine::new("FREE").a(arg);
                        f.op1_var = arg_var;
                        f
                    }
                    _ => ZLine::new("NOP"),
                };
            }
            // If the next non-NOP is `VERIFY_RETURN_TYPE T` where `T` is our
            // result, fold into `T = VERIFY_RETURN_TYPE <val>` (`type_inference_final_class`).
            let next = skip_nops(lines, ci + 1);
            if let Some(t) = lines[ci].res.tmp() {
                if next < len
                    && lines[next].op == "VERIFY_RETURN_TYPE"
                    && matches!(lines[next].res, Z::Unused)
                    && lines[next].op1.tmp() == Some(t)
                {
                    lines[ci] = ZLine::new("NOP");
                    lines[next] = ZLine::new("VERIFY_RETURN_TYPE").t(t).a(Z::Const(val));
                    changed = true;
                    continue;
                }
            }
            lines[ci] = make_qm_or_nop(lines[ci].res.clone(), lines[ci].res_var, val);
            changed = true;
        }
    }
    changed
}

fn skip_nops(lines: &[ZLine], mut idx: usize) -> usize {
    while idx < lines.len() && lines[idx].op == "NOP" {
        idx += 1;
    }
    idx
}

fn follow_jumps(lines: &[ZLine], mut target: usize) -> usize {
    for _ in 0..32 {
        let next = skip_nops(lines, target);
        if next < lines.len() && lines[next].op == "JMP" {
            if let Z::ZLabel(t) = lines[next].op1 {
                if t as usize == next {
                    return next;
                }
                target = t as usize;
                continue;
            }
        }
        return next;
    }
    target
}

fn same_z_operand(a: &Z, b: &Z) -> bool {
    match (a, b) {
        (Z::Cv(x), Z::Cv(y)) => x == y,
        (Z::Tmp(x), Z::Tmp(y)) => x == y,
        (Z::Const(x), Z::Const(y)) => same_constant(x, y),
        _ => false,
    }
}

fn drop_cond_line(cond: Z, cond_var: bool) -> ZLine {
    match cond {
        Z::Cv(c) => ZLine::new("CHECK_VAR").a(Z::Cv(c)),
        Z::Tmp(t) => {
            let mut l = ZLine::new("FREE").a(Z::Tmp(t));
            l.op1_var = cond_var;
            l
        }
        _ => ZLine::new("NOP"),
    }
}

/// `JMP L, L: RETURN` to the `RETURN` itself (`zend_optimizer_pass3`, and
/// the block pass's `zend_jmp_optimization`), unless the op array has a
/// `finally` (`ZEND_ACC_HAS_FINALLY_BLOCK`), which a `RETURN` would skip.
fn jmp_to_return(lines: &mut [ZLine], i: usize, target: usize, has_finally: bool) -> bool {
    if has_finally
        || !lines
            .get(target)
            .is_some_and(|l| matches!(l.op, "RETURN" | "RETURN_BY_REF" | "GENERATOR_RETURN"))
    {
        return false;
    }
    let pre = std::mem::take(&mut lines[i].pre);
    lines[i] = lines[target].clone();
    lines[i].pre = pre;
    true
}

/// Pass 3: Jump threading & redundant jump elimination.
fn pass3_jumps(lines: &mut [ZLine], has_finally: bool) -> bool {
    let mut changed = false;
    let len = lines.len();
    for i in 0..len {
        match lines[i].op {
            "JMP" => {
                if let Z::ZLabel(t) = lines[i].op1 {
                    let resolved = follow_jumps(lines, t as usize);
                    let next_ip = skip_nops(lines, i + 1);
                    if resolved == next_ip {
                        lines[i] = ZLine::new("NOP");
                        changed = true;
                    } else if jmp_to_return(lines, i, resolved, has_finally) {
                        changed = true;
                    } else if resolved != t as usize {
                        lines[i].op1 = Z::ZLabel(u32::try_from(resolved).unwrap_or(t));
                        changed = true;
                    }
                }
            }
            "JMPZ" | "JMPNZ" => {
                let is_z = lines[i].op == "JMPZ";
                if let Z::ZLabel(t) = lines[i].op2 {
                    let resolved = follow_jumps(lines, t as usize);
                    let next_ip = skip_nops(lines, i + 1);
                    if resolved == next_ip {
                        lines[i] = drop_cond_line(lines[i].op1.clone(), lines[i].op1_var);
                        changed = true;
                    } else {
                        let mut threaded = resolved;
                        if resolved < len {
                            let same = same_z_operand(&lines[i].op1, &lines[resolved].op1);
                            if same {
                                let tgt_is_z = lines[resolved].op == "JMPZ";
                                let tgt_is_nz = lines[resolved].op == "JMPNZ";
                                if (is_z && tgt_is_z) || (!is_z && tgt_is_nz) {
                                    if let Z::ZLabel(t2) = lines[resolved].op2 {
                                        threaded = follow_jumps(lines, t2 as usize);
                                    }
                                } else if (is_z && tgt_is_nz) || (!is_z && tgt_is_z) {
                                    threaded = follow_jumps(lines, resolved + 1);
                                }
                            }
                        }
                        if threaded != t as usize {
                            lines[i].op2 = Z::ZLabel(u32::try_from(threaded).unwrap_or(t));
                            changed = true;
                        }
                    }
                }
            }
            "JMPZ_EX"
            | "JMPNZ_EX"
            | "JMP_SET"
            | "COALESCE"
            | "JMP_NULL"
            | "FE_RESET_R"
            | "FE_RESET_RW"
            | "CATCH"
            | "BIND_INIT_STATIC_OR_JMP"
            | "JMP_FRAMELESS" => {
                if let Z::ZLabel(t) = lines[i].op2 {
                    let resolved = follow_jumps(lines, t as usize);
                    if resolved != t as usize {
                        lines[i].op2 = Z::ZLabel(u32::try_from(resolved).unwrap_or(t));
                        changed = true;
                    }
                }
            }
            "FE_FETCH_R" | "FE_FETCH_RW" => {
                if let Some(Z::ZLabel(t)) = lines[i].ext_jmp {
                    let resolved = follow_jumps(lines, t as usize);
                    if resolved != t as usize {
                        lines[i].ext_jmp = Some(Z::ZLabel(u32::try_from(resolved).unwrap_or(t)));
                        changed = true;
                    }
                }
            }
            "SWITCH_LONG" | "SWITCH_STRING" | "MATCH" => {
                let mut new_jt = None;
                if let Some(jt) = &lines[i].jt {
                    let mut jt_changed = false;
                    let mut out = Vec::with_capacity(jt.len());
                    for (k, tgt) in jt {
                        if let Z::ZLabel(t) = tgt {
                            let resolved = follow_jumps(lines, *t as usize);
                            if resolved != *t as usize {
                                jt_changed = true;
                                out.push((
                                    k.clone(),
                                    Z::ZLabel(u32::try_from(resolved).unwrap_or(*t)),
                                ));
                                continue;
                            }
                        }
                        out.push((k.clone(), tgt.clone()));
                    }
                    if jt_changed {
                        new_jt = Some(out);
                    }
                }
                if let Some(jt) = new_jt {
                    lines[i].jt = Some(jt);
                    changed = true;
                }
                if let Some(Z::ZLabel(t)) = lines[i].ext_jmp {
                    let resolved = follow_jumps(lines, t as usize);
                    if resolved != t as usize {
                        lines[i].ext_jmp = Some(Z::ZLabel(u32::try_from(resolved).unwrap_or(t)));
                        changed = true;
                    }
                }
            }
            _ => {}
        }
    }
    changed
}

fn count_tmp_uses(lines: &[ZLine]) -> HashMap<u32, usize> {
    let mut uses: HashMap<u32, usize> = HashMap::new();
    for l in lines {
        if l.op == "NOP" {
            continue;
        }
        if let Some(t) = l.op1.tmp() {
            *uses.entry(t).or_default() += 1;
        }
        if let Some(t) = l.op2.tmp() {
            *uses.entry(t).or_default() += 1;
        }
        // `ADD_ARRAY_ELEMENT` / `ADD_ARRAY_UNPACK` read-modify-write `res`.
        if matches!(l.op, "ADD_ARRAY_ELEMENT" | "ADD_ARRAY_UNPACK") {
            if let Some(t) = l.res.tmp() {
                *uses.entry(t).or_default() += 1;
            }
        }
    }
    uses
}

fn count_tmp_defs(lines: &[ZLine]) -> HashMap<u32, usize> {
    let mut defs: HashMap<u32, usize> = HashMap::new();
    for l in lines {
        if l.op == "NOP" {
            continue;
        }
        if let Some(t) = l.res.tmp() {
            *defs.entry(t).or_default() += 1;
        }
        if matches!(l.op, "FE_FETCH_R" | "FE_FETCH_RW") {
            if let Some(t) = l.op2.tmp() {
                *defs.entry(t).or_default() += 1;
            }
        }
    }
    defs
}

fn jump_target_set(lines: &[ZLine], try_targets: &[usize]) -> HashSet<usize> {
    let mut s = HashSet::new();
    for &t in try_targets {
        s.insert(t);
    }
    for l in lines {
        if l.op == "NOP" {
            continue;
        }
        for tgt in l.targets() {
            if let Z::ZLabel(x) = tgt {
                s.insert(*x as usize);
            }
        }
    }
    s
}

/// Whether `op` is pure (no observable side effects if its result is unused).
fn is_pure_op(op: &str) -> bool {
    matches!(
        op,
        "QM_ASSIGN"
            | "COPY_TMP"
            | "BOOL"
            | "BOOL_NOT"
            | "BW_NOT"
            | "TYPE_CHECK"
            | "IS_IDENTICAL"
            | "IS_NOT_IDENTICAL"
            | "INIT_ARRAY"
            | "FETCH_THIS"
            | "FUNC_NUM_ARGS"
            | "FUNC_GET_ARGS"
            | "GET_TYPE"
            | "GET_CLASS"
            | "GET_CALLED_CLASS"
            | "DEFINED"
            | "ISSET_ISEMPTY_CV"
            | "ISSET_ISEMPTY_THIS"
    )
}

/// Whether `op` is pure when operating on known non-object operands (or for DCE
/// of dead temporaries/locals).
fn is_pure_on_known(op: &str) -> bool {
    is_pure_op(op)
        || matches!(
            op,
            "ADD"
                | "SUB"
                | "MUL"
                | "CONCAT"
                | "FAST_CONCAT"
                | "BW_OR"
                | "BW_AND"
                | "BW_XOR"
                | "BOOL_XOR"
                | "IS_EQUAL"
                | "IS_NOT_EQUAL"
                | "IS_SMALLER"
                | "IS_SMALLER_OR_EQUAL"
                | "SPACESHIP"
                | "CAST"
                | "STRLEN"
                | "COUNT"
                | "ROPE_INIT"
                | "ROPE_ADD"
                | "ROPE_END"
        )
}

/// `zend_optimizer_update_op1_const` for `ECHO`: a constant put in place of
/// the operand becomes a string unless it is a float or an array
/// (`zend_optimizer_eval_cast` to `IS_STRING`), and an empty string leaves
/// nothing to echo. An `ECHO` of a literal the script wrote keeps it as it
/// is.
fn echo_substituted(l: &mut ZLine) {
    if l.op != "ECHO" {
        return;
    }
    let Z::Const(v) = &l.op1 else {
        return;
    };
    if let Some(s) = fold_cast_ext("(string)", v) {
        if s.as_str().is_some_and(ZStr::is_empty) {
            *l = ZLine::new("NOP");
        } else {
            l.op1 = Z::Const(s);
        }
    }
}

/// `zend_optimize_block`'s `ZEND_ECHO`: an `ECHO` of a constant that is no
/// float right after another such one in the same basic block takes both
/// as one string, and the first becomes a NOP. The NOPs between are the
/// ones `strip_nops` removes between the block pass's rounds. A float
/// stays apart (its string depends on the run-time `precision`), and so
/// does an array (its conversion warns).
fn merge_const_echos(lines: &mut [ZLine], try_targets: &[usize]) -> bool {
    let targets = jump_target_set(lines, try_targets);
    let mut changed = false;
    // The previous op, when it is an `ECHO` that can take the next one.
    let mut last: Option<usize> = None;
    let mut block_ended = false;
    for i in 0..lines.len() {
        if lines[i].op == "NOP" {
            continue;
        }
        if block_ended || targets.contains(&i) {
            last = None;
        }
        block_ended = ends_flow(lines[i].op) || lines[i].targets().next().is_some();
        let mergeable = lines[i].op == "ECHO"
            && matches!(&lines[i].op1, Z::Const(v)
                if !matches!(v.kind(), Kind::Float(_) | Kind::Array(_)));
        if !mergeable {
            last = None;
            continue;
        }
        if let Some(j) = last {
            let (Z::Const(a), Z::Const(b)) = (&lines[j].op1, &lines[i].op1) else {
                continue;
            };
            let mut ctx = CollectingContext::new();
            if let (Ok(a), Ok(b)) = (a.to_zstr(&mut ctx), b.to_zstr(&mut ctx)) {
                let mut joined = a.as_bytes().to_vec();
                joined.extend_from_slice(b.as_bytes());
                lines[i].op1 = Z::Const(Value::Str(ZStr::from(joined.as_slice())));
                lines[j] = ZLine::new("NOP");
                changed = true;
            }
        }
        last = Some(i);
    }
    changed
}

/// `zend_optimize_block`'s `ZEND_FREE` of the result `lines[src]` defines,
/// `lines[free]` being that `FREE` in the same block. `dce_fallback`: the
/// DCE pass runs but not on the SSA form ([`super::ssa::run_dfa`] declines
/// the op array), so a pure op whose result is only freed goes here.
fn free_source(
    lines: &mut [ZLine],
    src: usize,
    free: usize,
    dce_fallback: bool,
    ctx: &ZOptCtx<'_>,
) -> bool {
    /// `ZEND_FREE_VOID_CAST`: `(void)` keeps the `FREE` of a call's result.
    const FREE_VOID_CAST: u32 = 1 << 2;
    if lines[free].xv == FREE_VOID_CAST {
        return false;
    }
    let op = lines[src].op;
    if dce_fallback
        && (is_pure_op(op)
            || (is_pure_on_known(op)
                && !ctx.is_main
                && op_inputs_scalar_or_const(&lines[src], ctx)))
    {
        lines[src] = ZLine::new("NOP");
        lines[free] = ZLine::new("NOP");
        return true;
    }
    if lines[free].op1_var {
        // `V = OP, FREE(V) => OP. NOP`
        if matches!(
            op,
            "FETCH_R"
                | "FETCH_STATIC_PROP_R"
                | "FETCH_DIM_R"
                | "FETCH_OBJ_R"
                | "NEW"
                | "FETCH_THIS"
        ) {
            return false;
        }
        lines[free] = ZLine::new("NOP");
        unuse_result(&mut lines[src]);
        if op == "QM_ASSIGN" {
            if lines[src].op1.tmp().is_some() {
                lines[src].op = "FREE";
            } else {
                lines[src] = ZLine::new("NOP");
            }
        }
        return true;
    }
    match op {
        // The `BOOL` stays, its result unused: `zend_t_usage` converts it.
        "BOOL" | "BOOL_NOT" | "QM_ASSIGN" => {
            lines[free] = ZLine::new("NOP");
            convert_to_free_op1(&mut lines[src]);
            true
        }
        "ASSIGN"
        | "ASSIGN_DIM"
        | "ASSIGN_OBJ"
        | "ASSIGN_STATIC_PROP"
        | "ASSIGN_OP"
        | "ASSIGN_DIM_OP"
        | "ASSIGN_OBJ_OP"
        | "ASSIGN_STATIC_PROP_OP"
        | "PRE_INC_STATIC_PROP"
        | "PRE_DEC_STATIC_PROP"
        | "PRE_INC_OBJ"
        | "PRE_DEC_OBJ"
        | "PRE_INC"
        | "PRE_DEC"
        | "DO_FCALL"
        | "DO_ICALL"
        | "DO_UCALL"
        | "DO_FCALL_BY_NAME"
        | "YIELD"
        | "YIELD_FROM"
        | "INCLUDE_OR_EVAL" => {
            // `zend_op_may_elide_result`
            lines[free] = ZLine::new("NOP");
            unuse_result(&mut lines[src]);
            true
        }
        _ => false,
    }
}

fn unuse_result(l: &mut ZLine) {
    l.res = Z::Unused;
    l.res_var = false;
}

/// `zend_optimizer_convert_to_free_op1`.
fn convert_to_free_op1(l: &mut ZLine) {
    match l.op1 {
        Z::Cv(c) => {
            let pre = std::mem::take(&mut l.pre);
            *l = ZLine::new("CHECK_VAR").a(Z::Cv(c));
            l.pre = pre;
        }
        Z::Tmp(t) => {
            let (pre, var) = (std::mem::take(&mut l.pre), l.op1_var);
            *l = ZLine::new("FREE").a(Z::Tmp(t));
            l.op1_var = var;
            l.pre = pre;
        }
        _ => {
            let pre = std::mem::take(&mut l.pre);
            *l = ZLine::new("NOP");
            l.pre = pre;
        }
    }
}

/// Pass 5: Basic block optimizations (BOOL/BOOL_NOT folding, QM_ASSIGN
/// propagation, string cast before echo, match return folding, unused tmp +
/// FREE elision); the echo merging is [`merge_const_echos`].
fn pass5_blocks(lines: &mut [ZLine], ctx: &ZOptCtx<'_>, dce_fallback: bool) -> bool {
    let mut changed = false;
    let len = lines.len();
    let targets = jump_target_set(lines, &ctx.try_targets);
    let tmp_uses = count_tmp_uses(lines);
    let tmp_defs = count_tmp_defs(lines);

    // 1. Propagate `T = QM_ASSIGN Const` everywhere all defs of `T` agree on
    // the same constant (`ct_eval_frameless_002`).
    let mut const_tmps: HashMap<u32, Value> = HashMap::new();
    let mut bad_tmps: HashSet<u32> = HashSet::new();
    for l in lines.iter() {
        if l.op == "NOP" {
            continue;
        }
        if let Some(t) = l.res.tmp() {
            if l.op == "QM_ASSIGN" {
                if let Z::Const(v) = &l.op1 {
                    match const_tmps.get(&t) {
                        None => {
                            const_tmps.insert(t, v.clone());
                        }
                        Some(prev) if same_constant(prev, v) => {}
                        Some(_) => {
                            bad_tmps.insert(t);
                        }
                    }
                    continue;
                }
            }
            bad_tmps.insert(t);
        }
        if matches!(l.op, "FE_FETCH_R" | "FE_FETCH_RW") {
            if let Some(t) = l.op2.tmp() {
                bad_tmps.insert(t);
            }
        }
    }
    for t in &bad_tmps {
        const_tmps.remove(t);
    }
    if !const_tmps.is_empty() {
        for l in lines.iter_mut() {
            if l.op == "NOP" {
                continue;
            }
            // Don't substitute into ops that require a tmp/var operand.
            let skip_op1 = matches!(
                l.op,
                "FREE"
                    | "FE_FREE"
                    | "FE_FETCH_R"
                    | "FE_FETCH_RW"
                    | "ROPE_ADD"
                    | "ROPE_END"
                    | "FAST_RET"
                    | "DISCARD_EXCEPTION"
                    | "BIND_LEXICAL"
                    | "END_SILENCE"
                    | "SEND_REF"
                    | "SEND_VAR_NO_REF"
                    | "SEND_VAR_NO_REF_EX"
                    | "ASSIGN_REF"
                    | "ASSIGN"
                    | "ASSIGN_OP"
                    | "ASSIGN_DIM"
                    | "ASSIGN_DIM_OP"
                    | "ASSIGN_OBJ"
                    | "ASSIGN_OBJ_OP"
                    | "ASSIGN_OBJ_REF"
                    | "PRE_INC"
                    | "PRE_DEC"
                    | "POST_INC"
                    | "POST_DEC"
                    | "UNSET_DIM"
                    | "UNSET_OBJ"
                    | "FETCH_DIM_W"
                    | "FETCH_DIM_RW"
                    | "FETCH_DIM_UNSET"
                    | "FETCH_OBJ_W"
                    | "FETCH_OBJ_RW"
                    | "FETCH_OBJ_UNSET"
                    | "MAKE_REF"
                    | "SEPARATE"
                    | "VERIFY_RETURN_TYPE"
            );
            if !skip_op1 {
                if let Some(t) = l.op1.tmp() {
                    if let Some(v) = const_tmps.get(&t) {
                        l.op1 = Z::Const(v.clone());
                        l.op1_var = false;
                        if l.op == "SEND_VAR" {
                            l.op = "SEND_VAL";
                        } else if l.op == "SEND_VAR_EX" {
                            l.op = "SEND_VAL_EX";
                        }
                        echo_substituted(l);
                        changed = true;
                    }
                }
            }
            let skip_op2 = matches!(
                l.op,
                "FE_FETCH_R" | "FE_FETCH_RW" | "ASSIGN_REF" | "BIND_LEXICAL" | "FETCH_CLASS"
            );
            if !skip_op2 {
                if let Some(t) = l.op2.tmp() {
                    if let Some(v) = const_tmps.get(&t) {
                        l.op2 = Z::Const(v.clone());
                        l.op2_var = false;
                        changed = true;
                    }
                }
            }
        }
        // Remove FREE of constant tmps.
        for l in lines.iter_mut() {
            if l.op == "FREE" {
                if let Some(t) = l.op1.tmp() {
                    if const_tmps.contains_key(&t) {
                        *l = ZLine::new("NOP");
                        changed = true;
                    }
                }
            }
        }
        // `MAKE_NOP(src)`: a source each use of which took its constant.
        let uses = count_tmp_uses(lines);
        for l in lines.iter_mut() {
            if l.op == "QM_ASSIGN" && matches!(l.op1, Z::Const(_)) {
                if let Some(t) = l.res.tmp() {
                    if const_tmps.contains_key(&t) && !uses.contains_key(&t) {
                        let pre = std::mem::take(&mut l.pre);
                        *l = ZLine::new("NOP");
                        l.pre = pre;
                        changed = true;
                    }
                }
            }
        }
    }

    // 1b. Basic block CFG jump & constant-branch cleanup (also needed when only
    // PASS_5 is enabled, e.g. `gh18107_1` / `gh18107_2`).
    for i in 0..len {
        match lines[i].op {
            "JMPZ" => {
                if let (Z::Const(c), Z::ZLabel(target)) = (&lines[i].op1, &lines[i].op2) {
                    if let Some(t) = const_truthiness(c) {
                        let pre = std::mem::take(&mut lines[i].pre);
                        lines[i] = if t {
                            ZLine::new("NOP")
                        } else {
                            ZLine::new("JMP").a(Z::ZLabel(*target))
                        };
                        lines[i].pre = pre;
                        changed = true;
                    }
                } else if let Z::ZLabel(t) = lines[i].op2 {
                    let resolved = follow_jumps(lines, t as usize);
                    if resolved != t as usize {
                        lines[i].op2 = Z::ZLabel(u32::try_from(resolved).unwrap_or(t));
                        changed = true;
                    }
                }
            }
            "JMPNZ" => {
                if let (Z::Const(c), Z::ZLabel(target)) = (&lines[i].op1, &lines[i].op2) {
                    if let Some(t) = const_truthiness(c) {
                        let pre = std::mem::take(&mut lines[i].pre);
                        lines[i] = if t {
                            ZLine::new("JMP").a(Z::ZLabel(*target))
                        } else {
                            ZLine::new("NOP")
                        };
                        lines[i].pre = pre;
                        changed = true;
                    }
                } else if let Z::ZLabel(t) = lines[i].op2 {
                    let resolved = follow_jumps(lines, t as usize);
                    if resolved != t as usize {
                        lines[i].op2 = Z::ZLabel(u32::try_from(resolved).unwrap_or(t));
                        changed = true;
                    }
                }
            }
            "JMP" => {
                if let Z::ZLabel(t) = lines[i].op1 {
                    let resolved = follow_jumps(lines, t as usize);
                    let next_ip = skip_nops(lines, i + 1);
                    if resolved == next_ip && !ctx.try_targets.contains(&next_ip) {
                        let pre = std::mem::take(&mut lines[i].pre);
                        lines[i] = ZLine::new("NOP");
                        if !pre.is_empty() && next_ip < len {
                            lines[next_ip].pre.extend(pre);
                        }
                        changed = true;
                    } else if resolved == next_ip
                        && resolved < len
                        && lines[resolved].op == "JMP"
                        && matches!(lines[resolved].op1, Z::ZLabel(t2) if t2 as usize == resolved)
                    {
                        lines[i].op1 = Z::ZLabel(u32::try_from(i).unwrap_or(t));
                        changed = true;
                    } else if resolved != next_ip
                        && jmp_to_return(lines, i, resolved, ctx.has_finally)
                    {
                        changed = true;
                    } else if resolved != t as usize {
                        lines[i].op1 = Z::ZLabel(u32::try_from(resolved).unwrap_or(t));
                        changed = true;
                    }
                }
            }
            _ => {}
        }
    }

    // 1c. `list_assign_from_array_literal`: `T = INIT_ARRAY ...; T = ADD_ARRAY_ELEMENT ...;
    // FETCH_LIST_R T k; ...; FREE T` where `T` is ONLY used by `FETCH_LIST_R` and `FREE`.
    for i in 0..len {
        if lines[i].op == "INIT_ARRAY" && !lines[i].ext.contains("(ref)") {
            if let Some(arr_t) = lines[i].res.tmp() {
                changed |= try_elide_list_array(lines, i, arr_t, &targets);
            }
        }
    }

    // 1d. `sccp_026`: conflicting type checks:
    // `T = TYPE_CHECK (string) CV; T2 = BOOL_NOT T; T2 = JMPNZ_EX T2 L_exit;
    //  T3 = TYPE_CHECK (object) CV; ...` -> when `TYPE_CHECK (string)` was false
    // it jumped; when we fall through CV is `string`, so `TYPE_CHECK (object)` is false!
    for i in 0..len {
        if lines[i].op == "TYPE_CHECK" && lines[i].ext.trim() == "(string)" {
            if let (Some(cv), Some(t1)) = (lines[i].op1.cv(), lines[i].res.tmp()) {
                let n1 = skip_nops(lines, i + 1);
                let n2 = if n1 < len {
                    skip_nops(lines, n1 + 1)
                } else {
                    len
                };
                if n2 < len
                    && lines[n1].op == "BOOL_NOT"
                    && lines[n1].op1.tmp() == Some(t1)
                    && lines[n2].op == "JMPNZ_EX"
                    && lines[n2].op1.tmp() == lines[n1].res.tmp()
                {
                    if let Z::ZLabel(exit_lbl) = lines[n2].op2 {
                        let exit_u = exit_lbl as usize;
                        // In the fallthrough range (n2+1..exit_u), CV is known to be string,
                        // so any `TYPE_CHECK (object) CV` is statically `bool(false)`.
                        // If that leads into `JMPZ_EX` -> `BOOL` -> `JMPZ exit`, the whole
                        // RHS of `||` is dead: collapse to `JMPZ t1 (body); JMP (after)`.
                        let mut any = false;
                        for k in (n2 + 1)..exit_u.min(len) {
                            if lines[k].op == "TYPE_CHECK"
                                && lines[k].op1.cv() == Some(cv)
                                && parse_type_mask(&lines[k].ext) & (1 << 6) == 0
                            {
                                lines[k] = make_qm_or_nop(
                                    lines[k].res.clone(),
                                    lines[k].res_var,
                                    Value::Bool(false),
                                );
                                any = true;
                            }
                        }
                        // Also fold `T = JMPZ_EX bool(false) L` when `L` is `T2 = BOOL T`!
                        for k in (n2 + 1)..exit_u.min(len) {
                            if lines[k].op == "JMPZ_EX" {
                                if let (Z::Const(c), Z::ZLabel(tgt)) =
                                    (&lines[k].op1, &lines[k].op2)
                                {
                                    if const_truthiness(c) == Some(false) {
                                        let tu = *tgt as usize;
                                        if tu < len
                                            && lines[tu].op == "BOOL"
                                            && lines[tu].op1.tmp() == lines[k].res.tmp()
                                        {
                                            let r2 = lines[tu].res.clone();
                                            let r2v = lines[tu].res_var;
                                            lines[k] = ZLine::new("JMP").a(Z::ZLabel(*tgt));
                                            lines[tu] = make_qm_or_nop(r2, r2v, Value::Bool(false));
                                            any = true;
                                        }
                                    }
                                }
                            }
                        }
                        // If the `JMPNZ_EX` falls straight through to `T2 = QM_ASSIGN bool(false)`
                        // and `exit_u` is `JMPZ T2 after`, collapse:
                        // `T1 = TYPE_CHECK (string) CV`
                        // `JMPZ T1 (exit_u + 1)` (the `if` body, e.g. `RETURN null`)
                        // `JMP after`
                        let after_n2 = skip_nops(lines, n2 + 1);
                        let jmp_target = if after_n2 < len && lines[after_n2].op == "JMP" {
                            match lines[after_n2].op1 {
                                Z::ZLabel(t) => skip_nops(lines, t as usize),
                                _ => after_n2,
                            }
                        } else {
                            after_n2
                        };
                        if jmp_target < len
                            && lines[jmp_target].op == "QM_ASSIGN"
                            && lines[jmp_target].res.tmp() == lines[n2].res.tmp()
                            && matches!(&lines[jmp_target].op1, Z::Const(v) if const_truthiness(v) == Some(false))
                            && exit_u < len
                            && lines[exit_u].op == "JMPZ"
                            && lines[exit_u].op1.tmp() == lines[n2].res.tmp()
                        {
                            let body_start = skip_nops(lines, exit_u + 1);
                            let after_lbl = lines[exit_u].op2.clone();
                            lines[n1] = ZLine::new("JMPZ")
                                .a(Z::Tmp(t1))
                                .b(Z::ZLabel(u32::try_from(body_start).unwrap_or(0)));
                            lines[n2] = ZLine::new("JMP").a(after_lbl);
                            for k in (n2 + 1)..=exit_u {
                                lines[k] = ZLine::new("NOP");
                            }
                            any = true;
                        }
                        if any {
                            changed = true;
                        }
                    }
                }
            }
        }
    }

    // 2. Intra-block peephole patterns.
    for i in 0..len {
        if lines[i].op == "NOP" {
            continue;
        }
        let next = skip_nops(lines, i + 1);
        if next >= len || targets.contains(&next) {
            continue;
        }
        // `T = BOOL_NOT X; JMPZ/JMPNZ T L` (also safe even if `T` is reused
        // later in the function, e.g. `match/005`, as long as `T` is not read
        // after `next` before being redefined!).
        if matches!(lines[i].op, "BOOL_NOT" | "BOOL") {
            if let Some(t) = lines[i].res.tmp() {
                let is_not = lines[i].op == "BOOL_NOT";
                let src = lines[i].op1.clone();
                let src_var = lines[i].op1_var;
                if matches!(lines[next].op, "JMPZ" | "JMPNZ")
                    && lines[next].op1.tmp() == Some(t)
                    && tmp_dead_after_in_block(lines, next, t, &targets)
                {
                    let new_jmp = if is_not {
                        if lines[next].op == "JMPZ" {
                            "JMPNZ"
                        } else {
                            "JMPZ"
                        }
                    } else {
                        lines[next].op
                    };
                    let mut dropped_pre = std::mem::take(&mut lines[i].pre);
                    dropped_pre.push(t);
                    lines[i] = ZLine::new("NOP");
                    lines[next].op = new_jmp;
                    lines[next].op1 = src;
                    lines[next].op1_var = src_var;
                    lines[next].pre.extend(dropped_pre);
                    changed = true;
                    continue;
                }
                if tmp_uses.get(&t).copied().unwrap_or(0) == 1
                    && tmp_defs.get(&t).copied().unwrap_or(0) == 1
                {
                    match lines[next].op {
                        "BOOL_NOT" if lines[next].op1.tmp() == Some(t) => {
                            lines[i] = ZLine::new("NOP");
                            lines[next].op = if is_not { "BOOL" } else { "BOOL_NOT" };
                            lines[next].op1 = src;
                            lines[next].op1_var = src_var;
                            changed = true;
                            continue;
                        }
                        "BOOL" if lines[next].op1.tmp() == Some(t) => {
                            lines[i] = ZLine::new("NOP");
                            lines[next].op = if is_not { "BOOL_NOT" } else { "BOOL" };
                            lines[next].op1 = src;
                            lines[next].op1_var = src_var;
                            changed = true;
                            continue;
                        }
                        // (`=== true` and `=== false` are compiled to the
                        // question about the type; `!==` asks for all types
                        // but one, which C leaves as it is.)
                        "IS_IDENTICAL" | "IS_NOT_IDENTICAL" | "TYPE_CHECK" => {
                            let eq = lines[next].op != "IS_NOT_IDENTICAL";
                            let bool_lit = if lines[next].op == "TYPE_CHECK" {
                                match parse_type_mask(&lines[next].ext) {
                                    _ if lines[next].op1.tmp() != Some(t) => None,
                                    m if m == 1 << php_runtime::value::ty::TRUE => Some(true),
                                    m if m == 1 << php_runtime::value::ty::FALSE => Some(false),
                                    _ => None,
                                }
                            } else if lines[next].op1.tmp() == Some(t) {
                                match &lines[next].op2 {
                                    Z::Const(v) => v.as_bool(),
                                    _ => None,
                                }
                            } else if lines[next].op2.tmp() == Some(t) {
                                match &lines[next].op1 {
                                    Z::Const(v) => v.as_bool(),
                                    _ => None,
                                }
                            } else {
                                None
                            };
                            if let Some(b) = bool_lit {
                                // `BOOL_NOT X === true` -> `BOOL_NOT X`
                                // `BOOL_NOT X === false` -> `BOOL X`
                                // `BOOL X === true` -> `BOOL X`
                                // `BOOL X === false` -> `BOOL_NOT X`
                                let want_not = is_not ^ (!b) ^ (!eq);
                                let dst = lines[next].res.clone();
                                let dst_var = lines[next].res_var;
                                lines[i] = ZLine::new("NOP");
                                let mut nl = ZLine::new(if want_not { "BOOL_NOT" } else { "BOOL" })
                                    .r(dst)
                                    .a(src);
                                nl.op1_var = src_var;
                                nl.res_var = dst_var;
                                lines[next] = nl;
                                changed = true;
                                continue;
                            }
                        }
                        _ => {}
                    }
                }
            }
        }

        // `T = QM_ASSIGN X; RETURN T` -> `RETURN X` (when T single-use & single-def)
        if lines[i].op == "QM_ASSIGN" {
            if let Some(t) = lines[i].res.tmp() {
                if tmp_uses.get(&t).copied().unwrap_or(0) == 1
                    && tmp_defs.get(&t).copied().unwrap_or(0) == 1
                    && lines[next].op == "RETURN"
                    && lines[next].op1.tmp() == Some(t)
                {
                    let src = lines[i].op1.clone();
                    let src_var = lines[i].op1_var;
                    lines[i] = ZLine::new("NOP");
                    lines[next].op1 = src;
                    lines[next].op1_var = src_var;
                    changed = true;
                    continue;
                }
            }
        }

        // `T = QM_ASSIGN X; JMP end` where `end` is `RETURN T` (match arm return folding!)
        if lines[i].op == "QM_ASSIGN" && lines[next].op == "JMP" {
            if let (Some(t), Z::ZLabel(end)) = (lines[i].res.tmp(), &lines[next].op1) {
                let end_ip = follow_jumps(lines, *end as usize);
                if end_ip < len
                    && lines[end_ip].op == "RETURN"
                    && lines[end_ip].op1.tmp() == Some(t)
                    && matches!(&lines[i].op1, Z::Const(_))
                {
                    let c = lines[i].op1.clone();
                    lines[i] = ZLine::new("RETURN").a(c);
                    lines[next] = ZLine::new("NOP");
                    changed = true;
                    continue;
                }
            }
        }

        // `T = CAST (string) X; ECHO T` -> `ECHO X`
        if lines[i].op == "CAST" && lines[i].ext.trim() == "(string)" {
            if let Some(t) = lines[i].res.tmp() {
                if tmp_uses.get(&t).copied().unwrap_or(0) == 1
                    && tmp_defs.get(&t).copied().unwrap_or(0) == 1
                    && lines[next].op == "ECHO"
                    && lines[next].op1.tmp() == Some(t)
                {
                    let src = lines[i].op1.clone();
                    let src_var = lines[i].op1_var;
                    lines[i] = ZLine::new("NOP");
                    lines[next].op1 = src;
                    lines[next].op1_var = src_var;
                    changed = true;
                    continue;
                }
            }
        }

        // `V = FETCH_CLASS Const(Str); T = INSTANCEOF X V` -> `T = INSTANCEOF X Const(Str)` (`sccp_024`)
        if lines[i].op == "FETCH_CLASS" && lines[i].op2.const_str().is_some() {
            if let Some(t) = lines[i].res.tmp() {
                if tmp_uses.get(&t).copied().unwrap_or(0) == 1
                    && tmp_defs.get(&t).copied().unwrap_or(0) == 1
                    && lines[next].op == "INSTANCEOF"
                    && lines[next].op2.tmp() == Some(t)
                {
                    let name = lines[i].op2.clone();
                    lines[i] = ZLine::new("NOP");
                    lines[next].op2 = name;
                    lines[next].op2_var = false;
                    changed = true;
                    continue;
                }
            }
        }

        // `T = op; FREE T`: `zend_optimize_block`'s `ZEND_FREE`, then
        // `zend_t_usage` on the result the `FREE` no longer reads.
        if lines[next].op == "FREE" && !lines[next].free_on_return {
            if let (Some(t), Some(ft)) = (lines[i].res.tmp(), lines[next].op1.tmp()) {
                if t == ft
                    && tmp_uses.get(&t).copied().unwrap_or(0) == 1
                    && tmp_defs.get(&t).copied().unwrap_or(0) == 1
                    && free_source(lines, i, next, dce_fallback, ctx)
                {
                    changed = true;
                    continue;
                }
            }
        }
    }

    // 3. Collapse identical `RETURN Const` arms targeted by `MATCH`/`SWITCH_*`
    // (php-src's block pass merges identical return blocks).
    for i in 0..len {
        if !matches!(lines[i].op, "MATCH" | "SWITCH_LONG" | "SWITCH_STRING") {
            continue;
        }
        let mut seen: Vec<(Value, u32)> = Vec::new();
        let mut updates: Vec<(usize, u32)> = Vec::new();
        if let Some(jt) = &lines[i].jt {
            for (k_idx, (_, tgt)) in jt.iter().enumerate() {
                if let Z::ZLabel(t) = *tgt {
                    let ip = skip_nops(lines, t as usize);
                    if ip < len && lines[ip].op == "RETURN" {
                        if let Z::Const(v) = &lines[ip].op1 {
                            if let Some((_, first_t)) =
                                seen.iter().find(|(sv, _)| same_constant(sv, v))
                            {
                                if *first_t != t {
                                    updates.push((k_idx, *first_t));
                                }
                            } else {
                                seen.push((v.clone(), t));
                            }
                        }
                    }
                }
            }
        }
        if !updates.is_empty() {
            if let Some(jt) = &mut lines[i].jt {
                for (k_idx, first_t) in updates {
                    jt[k_idx].1 = Z::ZLabel(first_t);
                }
            }
            changed = true;
        }
    }

    changed
}

/// Whether temporary `t` is never read after instruction `after_idx` before
/// being redefined (or reaching function exit / jump).
fn tmp_dead_after_in_block(
    lines: &[ZLine],
    after_idx: usize,
    t: u32,
    _targets: &HashSet<usize>,
) -> bool {
    // Check both the fallthrough path and the jump target (if `after_idx` jumps).
    let mut starts = vec![after_idx + 1];
    for tgt in lines[after_idx].targets() {
        if let Z::ZLabel(lbl) = tgt {
            starts.push(*lbl as usize);
        }
    }
    for s in starts {
        for l in &lines[s.min(lines.len())..] {
            if l.op == "NOP" {
                continue;
            }
            if l.op1.tmp() == Some(t) || l.op2.tmp() == Some(t) {
                return false;
            }
            if l.res.tmp() == Some(t) {
                break;
            }
            if ends_flow(l.op) {
                break;
            }
        }
    }
    true
}

/// Elides `[$a, $b] = [$x, $y]` array construction (`list_assign_from_array_literal`):
/// when `arr_t = INIT_ARRAY ...; arr_t = ADD_ARRAY_ELEMENT ...` is ONLY read by
/// `FETCH_LIST_R arr_t int(k)` and `FREE arr_t` inside the same basic block.
fn try_elide_list_array(
    lines: &mut [ZLine],
    start: usize,
    arr_t: u32,
    targets: &HashSet<usize>,
) -> bool {
    let len = lines.len();
    let mut elems: Vec<(usize, Z, bool)> = Vec::new();
    match (&lines[start].op1, &lines[start].op2) {
        (Z::Unused, _) => return false,
        (v, Z::Text(t)) if t == "NEXT" => {
            elems.push((start, v.clone(), lines[start].op1_var));
        }
        _ => return false,
    }
    let mut free_idx = None;
    let mut fetches: Vec<(usize, usize, u32)> = Vec::new();
    let mut j = start + 1;
    while j < len {
        if targets.contains(&j) {
            return false;
        }
        let l = &lines[j];
        if l.op == "NOP" {
            j += 1;
            continue;
        }
        if l.op == "ADD_ARRAY_ELEMENT" && l.res.tmp() == Some(arr_t) && !l.ext.contains("(ref)") {
            if !fetches.is_empty() {
                return false;
            }
            if matches!(&l.op2, Z::Text(t) if t == "NEXT") {
                elems.push((j, l.op1.clone(), l.op1_var));
                j += 1;
                continue;
            }
            return false;
        }
        if l.op == "FETCH_LIST_R" && l.op1.tmp() == Some(arr_t) {
            let (Some(k), Some(dst_t)) = (l.op2.const_int(), l.res.tmp()) else {
                return false;
            };
            let Ok(ku) = usize::try_from(k) else {
                return false;
            };
            if ku >= elems.len() {
                return false;
            }
            fetches.push((j, ku, dst_t));
            j += 1;
            continue;
        }
        if l.op == "FREE" && l.op1.tmp() == Some(arr_t) {
            free_idx = Some(j);
            break;
        }
        if l.op1.tmp() == Some(arr_t) || l.op2.tmp() == Some(arr_t) || l.res.tmp() == Some(arr_t) {
            return false;
        }
        if ends_flow(l.op) {
            return false;
        }
        j += 1;
    }
    let Some(fi) = free_idx else { return false };
    if fetches.is_empty() {
        return false;
    }
    // Check `arr_t` is not referenced after `fi`.
    for l in &lines[fi + 1..] {
        if l.op1.tmp() == Some(arr_t) || l.op2.tmp() == Some(arr_t) {
            return false;
        }
    }
    // Replace each element slot with a `QM_ASSIGN` into a fresh tmp (if it was a CV
    // that gets overwritten before its FETCH_LIST_R), or reuse its tmp directly!
    let mut max_t = 0u32;
    for l in lines.iter() {
        for z in [&l.op1, &l.op2, &l.res] {
            if let Some(t) = z.tmp() {
                max_t = max_t.max(t);
            }
        }
    }
    let mut elem_vals: Vec<(Z, bool)> = Vec::with_capacity(elems.len());
    for &(ei, ref v, v_var) in &elems {
        match v {
            Z::Cv(c) => {
                // Capture CV into a temp at the original position so swaps like `[$a, $b] = [$b, $a + $b]` preserve order!
                max_t += 1;
                let t = max_t;
                lines[ei] = ZLine::new("QM_ASSIGN").t(t).a(Z::Cv(*c));
                elem_vals.push((Z::Tmp(t), false));
            }
            Z::Tmp(t) => {
                lines[ei] = ZLine::new("NOP");
                elem_vals.push((Z::Tmp(*t), v_var));
            }
            Z::Const(c) => {
                lines[ei] = ZLine::new("NOP");
                elem_vals.push((Z::Const(c.clone()), false));
            }
            _ => return false,
        }
    }
    for (fj, ku, dst_t) in fetches {
        let (ref ev, ev_var) = elem_vals[ku];
        // If immediately followed by `ASSIGN target, dst_t`, fold `ev` straight into `ASSIGN`!
        let nxt = skip_nops(lines, fj + 1);
        if nxt < len && lines[nxt].op == "ASSIGN" && lines[nxt].op2.tmp() == Some(dst_t) {
            lines[fj] = ZLine::new("NOP");
            lines[nxt].op2 = ev.clone();
            lines[nxt].op2_var = ev_var;
        } else {
            let mut l = ZLine::new("QM_ASSIGN").t(dst_t).a(ev.clone());
            l.op1_var = ev_var;
            lines[fj] = l;
        }
    }
    lines[fi] = ZLine::new("NOP");
    true
}

#[derive(Clone, Debug)]
enum Lattice {
    #[allow(dead_code)]
    Top,
    Const(Value),
    /// Partial array: known elements + optional next auto-increment int key.
    Partial(ZArray, Option<i64>),
    /// Non-escaping local plain object (`stdClass` or plain script class): known properties.
    PartialObj(ZArray),
    Undef,
    Bottom,
}

impl Lattice {
    fn is_same(&self, other: &Self) -> bool {
        match (self, other) {
            (Lattice::Top, Lattice::Top)
            | (Lattice::Undef, Lattice::Undef)
            | (Lattice::Bottom, Lattice::Bottom) => true,
            (Lattice::Const(a), Lattice::Const(b)) => same_constant(a, b),
            (Lattice::Partial(a, na), Lattice::Partial(b, nb)) => {
                na == nb
                    && a.len() == b.len()
                    && a.iter()
                        .zip(b.iter())
                        .all(|((ka, va), (kb, vb))| ka == kb && same_constant(va, vb))
            }
            (Lattice::PartialObj(a), Lattice::PartialObj(b)) => {
                a.len() == b.len()
                    && a.iter()
                        .zip(b.iter())
                        .all(|((ka, va), (kb, vb))| ka == kb && same_constant(va, vb))
            }
            _ => false,
        }
    }
}

fn meet(a: &Lattice, b: &Lattice) -> Lattice {
    match (a, b) {
        (Lattice::Top, x) | (x, Lattice::Top) => x.clone(),
        (Lattice::Undef, Lattice::Undef) => Lattice::Undef,
        (Lattice::Const(x), Lattice::Const(y)) if same_constant(x, y) => Lattice::Const(x.clone()),
        (Lattice::Const(x), Lattice::Const(y)) => match (x.kind(), y.kind()) {
            (Kind::Array(ax), Kind::Array(ay)) => common_array(ax, ay),
            _ => Lattice::Bottom,
        },
        (Lattice::Const(x), Lattice::Partial(ay, _))
        | (Lattice::Partial(ay, _), Lattice::Const(x)) => match x.kind() {
            Kind::Array(ax) => common_array(ax, ay),
            _ => Lattice::Bottom,
        },
        (Lattice::Partial(ax, _), Lattice::Partial(ay, _)) => common_array(ax, ay),
        (Lattice::PartialObj(ax), Lattice::PartialObj(ay)) => {
            let mut common = ZArray::new();
            let h = common.make_mut();
            for (k, v) in ax {
                if ay.get(k).is_some_and(|w| same_constant(v, w)) {
                    h.insert(k.clone(), v.clone());
                }
            }
            Lattice::PartialObj(common)
        }
        _ => Lattice::Bottom,
    }
}

fn common_array(a: &ZArray, b: &ZArray) -> Lattice {
    let mut common = ZArray::new();
    let h = common.make_mut();
    for (k, v) in a {
        if b.get(k).is_some_and(|w| same_constant(v, w)) {
            h.insert(k.clone(), v.clone());
        }
    }
    Lattice::Partial(common, None)
}

fn has_dynamic_var_access(lines: &[ZLine]) -> bool {
    lines.iter().any(|l| {
        matches!(
            l.op,
            "FETCH_R"
                | "FETCH_W"
                | "FETCH_RW"
                | "FETCH_IS"
                | "FETCH_FUNC_ARG"
                | "FETCH_UNSET"
                | "UNSET_VAR"
                | "ISSET_ISEMPTY_VAR"
                | "INCLUDE_OR_EVAL"
                | "FETCH_GLOBALS"
                | "BIND_GLOBAL"
        ) || (matches!(
            l.op,
            "INIT_FCALL" | "INIT_FCALL_BY_NAME" | "INIT_NS_FCALL_BY_NAME"
        ) && l.op2.const_str().is_some_and(|s| {
            let lc = s.as_bytes().to_ascii_lowercase();
            matches!(
                lc.as_slice(),
                b"extract" | b"compact" | b"get_defined_vars" | b"parse_str" | b"func_get_args"
            )
        }))
    })
}

/// Pass 8: Forward CFG SCCP over `ZLine`s (propagating CV & Tmp constants and
/// partial arrays across basic blocks, pruning constant branches).
fn pass8_sccp(lines: &mut [ZLine], ctx: &ZOptCtx<'_>) -> bool {
    if ctx.is_main || ctx.has_try || has_dynamic_var_access(lines) {
        return false;
    }
    let len = lines.len();
    if len == 0 {
        return false;
    }

    // Discover basic blocks.
    let mut leaders = vec![false; len + 1];
    leaders[0] = true;
    for (i, l) in lines.iter().enumerate() {
        if l.op == "NOP" {
            continue;
        }
        let mut branches = false;
        for tgt in l.targets() {
            if let Z::ZLabel(t) = tgt {
                branches = true;
                if (*t as usize) <= len {
                    leaders[*t as usize] = true;
                }
            }
        }
        if branches || ends_flow(l.op) {
            leaders[i + 1] = true;
        }
    }
    let mut starts = Vec::new();
    for i in 0..len {
        if leaders[i] {
            starts.push(i);
        }
    }
    starts.push(len);
    let nb = starts.len() - 1;
    let mut inst_block = vec![0usize; len + 1];
    for b in 0..nb {
        for k in starts[b]..starts[b + 1] {
            inst_block[k] = b;
        }
    }
    inst_block[len] = nb;

    // Identify CVs that may become references (never propagate those).
    let mut ref_cvs = vec![false; ctx.ncv];
    for (i, p) in ctx.func.params.iter().enumerate() {
        if p.by_ref && i < ctx.ncv {
            ref_cvs[i] = true;
        }
    }
    for u in &ctx.func.uses {
        if u.by_ref && (u.cv as usize) < ctx.ncv {
            ref_cvs[u.cv as usize] = true;
        }
    }
    for l in lines.iter() {
        match l.op {
            "ASSIGN_REF" | "BIND_STATIC" | "BIND_GLOBAL" | "MAKE_REF" | "SEND_REF"
            | "SEND_FUNC_ARG" | "SEND_VAR_EX" | "FE_FETCH_RW" => {
                if let Some(c) = l.op1.cv() {
                    if (c as usize) < ctx.ncv {
                        ref_cvs[c as usize] = true;
                    }
                }
                if let Some(c) = l.op2.cv() {
                    if (c as usize) < ctx.ncv {
                        ref_cvs[c as usize] = true;
                    }
                }
            }
            "BIND_LEXICAL" if l.ext.contains("(ref)") => {
                if let Some(c) = l.op2.cv() {
                    if (c as usize) < ctx.ncv {
                        ref_cvs[c as usize] = true;
                    }
                }
            }
            _ => {}
        }
    }

    // Entry CV state: params/uses are Bottom; other locals are Undef.
    let mut entry = vec![Lattice::Undef; ctx.ncv];
    for i in 0..ctx.func.params.len().min(ctx.ncv) {
        entry[i] = Lattice::Bottom;
    }
    for u in &ctx.func.uses {
        if (u.cv as usize) < ctx.ncv {
            entry[u.cv as usize] = Lattice::Bottom;
        }
    }
    if ctx.func.flags & flags::ARROW != 0 {
        for e in &mut entry {
            *e = Lattice::Bottom;
        }
    }

    let mut block_in: Vec<Option<Vec<Lattice>>> = vec![None; nb];
    block_in[0] = Some(entry);
    let mut worklist = vec![0usize];
    let mut in_wl = vec![false; nb];
    in_wl[0] = true;

    let mut iterations = 0usize;
    while let Some(b) = worklist.pop() {
        in_wl[b] = false;
        iterations += 1;
        if iterations > nb.saturating_mul(64).max(256) {
            return false;
        }
        let Some(mut cvs) = block_in[b].clone() else {
            continue;
        };
        let mut tmps: HashMap<u32, Lattice> = HashMap::new();
        let (bs, be) = (starts[b], starts[b + 1]);
        let mut next_blocks: Vec<usize> = Vec::new();
        let mut terminated = false;

        for i in bs..be {
            if lines[i].op == "NOP" {
                continue;
            }
            let (step_targets, ends) = sccp_eval_line(
                lines,
                i,
                ctx,
                &mut cvs,
                &mut tmps,
                &ref_cvs,
                len,
                &inst_block,
            );
            if ends {
                next_blocks = step_targets;
                terminated = true;
                break;
            }
        }
        if !terminated && b + 1 < nb {
            next_blocks.push(b + 1);
        }

        for succ in next_blocks {
            if succ >= nb {
                continue;
            }
            let mut updated = false;
            match &mut block_in[succ] {
                None => {
                    block_in[succ] = Some(cvs.clone());
                    updated = true;
                }
                Some(existing) => {
                    for (slot, incoming) in existing.iter_mut().zip(&cvs) {
                        let m = meet(slot, incoming);
                        if !slot.is_same(&m) {
                            *slot = m;
                            updated = true;
                        }
                    }
                }
            }
            if updated && !in_wl[succ] {
                in_wl[succ] = true;
                worklist.push(succ);
            }
        }
    }

    // Rewrite pass: replay each reachable block with its converged entry state
    // and substitute constant operands / fold constant instructions.
    let mut changed = false;
    for b in 0..nb {
        let Some(mut cvs) = block_in[b].clone() else {
            continue;
        };
        let mut tmps: HashMap<u32, Lattice> = HashMap::new();
        let (bs, be) = (starts[b], starts[b + 1]);
        for i in bs..be {
            if lines[i].op == "NOP" {
                continue;
            }
            let op = lines[i].op;
            // Substitute constant reads on op1 / op2 where valid.
            let can_sub_op1 = !matches!(
                op,
                "ASSIGN"
                    | "ASSIGN_OP"
                    | "ASSIGN_DIM"
                    | "ASSIGN_DIM_OP"
                    | "ASSIGN_OBJ"
                    | "ASSIGN_OBJ_OP"
                    | "ASSIGN_REF"
                    | "ASSIGN_OBJ_REF"
                    | "PRE_INC"
                    | "PRE_DEC"
                    | "POST_INC"
                    | "POST_DEC"
                    | "PRE_INC_OBJ"
                    | "PRE_DEC_OBJ"
                    | "POST_INC_OBJ"
                    | "POST_DEC_OBJ"
                    | "UNSET_CV"
                    | "UNSET_DIM"
                    | "UNSET_OBJ"
                    | "BIND_STATIC"
                    | "BIND_GLOBAL"
                    | "BIND_LEXICAL"
                    | "SEND_REF"
                    | "SEND_VAR_NO_REF"
                    | "SEND_VAR_NO_REF_EX"
                    | "SEND_FUNC_ARG"
                    | "FE_FETCH_R"
                    | "FE_FETCH_RW"
                    | "FE_FREE"
                    | "FREE"
                    | "CHECK_VAR"
                    | "MAKE_REF"
                    | "SEPARATE"
                    | "ROPE_ADD"
                    | "ROPE_END"
                    | "FETCH_DIM_W"
                    | "FETCH_DIM_RW"
                    | "FETCH_DIM_UNSET"
                    | "FETCH_OBJ_W"
                    | "FETCH_OBJ_RW"
                    | "FETCH_OBJ_UNSET"
                    | "ISSET_ISEMPTY_CV"
                    | "ISSET_ISEMPTY_DIM_OBJ"
                    | "COALESCE"
            );
            if can_sub_op1 {
                if let Some(v) = lookup_const(&lines[i].op1, &cvs, &tmps) {
                    if !lines[i].op1.is_const() {
                        lines[i].op1 = Z::Const(v);
                        lines[i].op1_var = false;
                        if lines[i].op == "SEND_VAR" {
                            lines[i].op = "SEND_VAL";
                        } else if lines[i].op == "SEND_VAR_EX" {
                            lines[i].op = "SEND_VAL_EX";
                        }
                        echo_substituted(&mut lines[i]);
                        changed = true;
                    }
                }
            }
            let can_sub_op2 = !matches!(
                op,
                "FE_FETCH_R"
                    | "FE_FETCH_RW"
                    | "ASSIGN_REF"
                    | "BIND_LEXICAL"
                    | "JMPZ"
                    | "JMPNZ"
                    | "JMPZ_EX"
                    | "JMPNZ_EX"
                    | "JMP_SET"
                    | "COALESCE"
                    | "JMP_NULL"
                    | "FE_RESET_R"
                    | "FE_RESET_RW"
                    | "CATCH"
            );
            if can_sub_op2 {
                if let Some(v) = lookup_const(&lines[i].op2, &cvs, &tmps) {
                    // `FETCH_CLASS` only accepts string constants (`sccp_024`:
                    // non-string constants must stay as CV so runtime throws TypeError).
                    let ok = op != "FETCH_CLASS" || v.as_str().is_some();
                    if ok && !lines[i].op2.is_const() {
                        lines[i].op2 = Z::Const(v);
                        lines[i].op2_var = false;
                        changed = true;
                    }
                }
            }

            // Special: `ISSET_ISEMPTY_CV`, `ISSET_ISEMPTY_DIM_OBJ`, `FETCH_DIM_R`,
            // `FETCH_OBJ_R`, `ARRAY_KEY_EXISTS`, `COALESCE`!
            if op == "ISSET_ISEMPTY_CV" {
                if let Some(c) = lines[i].op1.cv() {
                    let empty = lines[i].ext.contains("(empty)");
                    let res = match cvs.get(c as usize) {
                        Some(Lattice::Const(v)) => {
                            if empty {
                                const_truthiness(v).map(|t| !t)
                            } else {
                                Some(!v.is_null())
                            }
                        }
                        Some(Lattice::Undef) => Some(empty),
                        _ => None,
                    };
                    if let Some(b) = res {
                        lines[i] =
                            make_qm_or_nop(lines[i].res.clone(), lines[i].res_var, Value::Bool(b));
                        changed = true;
                    }
                }
            } else if op == "ISSET_ISEMPTY_DIM_OBJ" {
                if let Some(k) = lookup_const(&lines[i].op2, &cvs, &tmps) {
                    let empty = lines[i].ext.contains("(empty)");
                    let res = match lookup_lattice(&lines[i].op1, &cvs, &tmps) {
                        Lattice::Const(c) => fold_isset_dim(&c, &k, empty, false),
                        Lattice::Partial(a, _) => fold_isset_dim(&Value::Array(a), &k, empty, true),
                        Lattice::Undef => Some(empty),
                        _ => None,
                    };
                    if let Some(b) = res {
                        lines[i] =
                            make_qm_or_nop(lines[i].res.clone(), lines[i].res_var, Value::Bool(b));
                        changed = true;
                    }
                }
            } else if matches!(op, "FETCH_DIM_R" | "FETCH_LIST_R") {
                if let Some(k) = lookup_const(&lines[i].op2, &cvs, &tmps) {
                    let res = match lookup_lattice(&lines[i].op1, &cvs, &tmps) {
                        Lattice::Const(c) => fold_fetch_dim(&c, &k, op == "FETCH_LIST_R"),
                        Lattice::Partial(a, _) => {
                            fold_fetch_dim(&Value::Array(a), &k, op == "FETCH_LIST_R")
                        }
                        _ => None,
                    };
                    if let Some(v) = res {
                        lines[i] = make_qm_or_nop(lines[i].res.clone(), lines[i].res_var, v);
                        changed = true;
                    }
                }
            } else if op == "FETCH_OBJ_R" {
                if let Some(prop) =
                    lookup_const(&lines[i].op2, &cvs, &tmps).and_then(|v| v.as_str().cloned())
                {
                    if let Lattice::PartialObj(props) = lookup_lattice(&lines[i].op1, &cvs, &tmps) {
                        if let Some(v) = props.get(&ArrayKey::Str(prop)).cloned() {
                            if is_plain_const(&v) {
                                lines[i] =
                                    make_qm_or_nop(lines[i].res.clone(), lines[i].res_var, v);
                                changed = true;
                            }
                        }
                    }
                }
            } else if op == "ISSET_ISEMPTY_PROP_OBJ" {
                if let Some(prop) =
                    lookup_const(&lines[i].op2, &cvs, &tmps).and_then(|v| v.as_str().cloned())
                {
                    if let Lattice::PartialObj(props) = lookup_lattice(&lines[i].op1, &cvs, &tmps) {
                        if let Some(v) = props.get(&ArrayKey::Str(prop)) {
                            let empty = lines[i].ext.contains("(empty)");
                            let b = if empty {
                                const_truthiness(v).map(|t| !t)
                            } else {
                                Some(!v.is_null())
                            };
                            if let Some(b) = b {
                                lines[i] = make_qm_or_nop(
                                    lines[i].res.clone(),
                                    lines[i].res_var,
                                    Value::Bool(b),
                                );
                                changed = true;
                            }
                        }
                    }
                }
            } else if op == "ARRAY_KEY_EXISTS" {
                if let Some(k) = lookup_const(&lines[i].op1, &cvs, &tmps) {
                    let res = match lookup_lattice(&lines[i].op2, &cvs, &tmps) {
                        Lattice::Const(a) => fold_array_key_exists(&k, &a, false),
                        Lattice::Partial(a, _) => fold_array_key_exists(&k, &Value::Array(a), true),
                        _ => None,
                    };
                    if let Some(b) = res {
                        lines[i] =
                            make_qm_or_nop(lines[i].res.clone(), lines[i].res_var, Value::Bool(b));
                        changed = true;
                    }
                }
            } else if op == "COALESCE" {
                // `coalesce.phpt`: `$test = $test ?? true; return $test;` or
                // `$test ??= true; return $test;` when `$test` is known `Undef`.
                if let (Some(c), Z::ZLabel(target)) = (lines[i].op1.cv(), lines[i].op2.clone()) {
                    if matches!(cvs.get(c as usize), Some(Lattice::Undef)) {
                        let tu = (target as usize).min(len);
                        let n1 = skip_nops(lines, i + 1);
                        // Case a: `T = COALESCE CV target; T = QM_ASSIGN Const; ASSIGN CV T`
                        if n1 < tu
                            && lines[n1].op == "QM_ASSIGN"
                            && lines[n1].res.tmp() == lines[i].res.tmp()
                            && matches!(&lines[n1].op1, Z::Const(v) if is_plain_const(v))
                        {
                            let cval = lines[n1].op1.clone();
                            let t_after = skip_nops(lines, tu);
                            if t_after < len
                                && lines[t_after].op == "ASSIGN"
                                && lines[t_after].op1.cv() == Some(c)
                                && lines[t_after].op2.tmp() == lines[i].res.tmp()
                                && matches!(lines[t_after].res, Z::Unused)
                            {
                                lines[n1] = ZLine::new("NOP");
                                lines[t_after].op2 = cval;
                                lines[t_after].op2_var = false;
                                lines[i].op2 = Z::ZLabel(u32::try_from(t_after).unwrap_or(target));
                                changed = true;
                            }
                        } else if n1 < tu
                            && lines[n1].op == "ASSIGN"
                            && lines[n1].op1.cv() == Some(c)
                            && matches!(&lines[n1].op2, Z::Const(v) if is_plain_const(v))
                        {
                            // Case b: `T = COALESCE CV target; ASSIGN CV Const; T = QM_ASSIGN Const; FREE T`
                            let t_after = skip_nops(lines, tu);
                            if t_after < len
                                && lines[t_after].op == "FREE"
                                && lines[t_after].op1.tmp() == lines[i].res.tmp()
                            {
                                let n2 = skip_nops(lines, n1 + 1);
                                if n2 < tu
                                    && lines[n2].op == "QM_ASSIGN"
                                    && lines[n2].res.tmp() == lines[i].res.tmp()
                                {
                                    lines[n2] = ZLine::new("NOP");
                                    lines[t_after] = ZLine::new("NOP");
                                    let after_free = skip_nops(lines, t_after + 1);
                                    lines[i].op2 =
                                        Z::ZLabel(u32::try_from(after_free).unwrap_or(target));
                                    changed = true;
                                }
                            }
                        }
                    }
                }
            } else if op == "ASSIGN_OP" {
                if let (Some(c), Some(b_val)) =
                    (lines[i].op1.cv(), lookup_const(&lines[i].op2, &cvs, &tmps))
                {
                    if let Some(Lattice::Const(a_val)) = cvs.get(c as usize) {
                        let sub = lines[i]
                            .ext
                            .trim()
                            .trim_start_matches('(')
                            .trim_end_matches(')');
                        if let Some(v) = fold_bin_zop(sub, a_val, &b_val) {
                            let r = lines[i].res.clone();
                            let rv = lines[i].res_var;
                            let mut nl = ZLine::new("ASSIGN").r(r).a(Z::Cv(c)).b(Z::Const(v));
                            nl.res_var = rv;
                            lines[i] = nl;
                            changed = true;
                        }
                    }
                }
            }

            // Advance lattice state for next instruction in block.
            let (_, ends) = sccp_eval_line(
                lines,
                i,
                ctx,
                &mut cvs,
                &mut tmps,
                &ref_cvs,
                len,
                &inst_block,
            );
            if ends {
                break;
            }
        }
    }
    changed
}

fn lookup_lattice(z: &Z, cvs: &[Lattice], tmps: &HashMap<u32, Lattice>) -> Lattice {
    match z {
        Z::Const(v) => Lattice::Const(v.clone()),
        Z::Cv(c) => cvs.get(*c as usize).cloned().unwrap_or(Lattice::Bottom),
        Z::Tmp(t) => tmps.get(t).cloned().unwrap_or(Lattice::Bottom),
        _ => Lattice::Bottom,
    }
}

fn lookup_const(z: &Z, cvs: &[Lattice], tmps: &HashMap<u32, Lattice>) -> Option<Value> {
    match lookup_lattice(z, cvs, tmps) {
        Lattice::Const(v) => Some(v),
        _ => None,
    }
}

fn set_res(
    l: &ZLine,
    val: Lattice,
    cvs: &mut [Lattice],
    tmps: &mut HashMap<u32, Lattice>,
    ref_cvs: &[bool],
) {
    match &l.res {
        Z::Tmp(t) => {
            tmps.insert(*t, val);
        }
        Z::Cv(c) => {
            if let Some(slot) = cvs.get_mut(*c as usize) {
                *slot = if ref_cvs.get(*c as usize).copied().unwrap_or(false) {
                    Lattice::Bottom
                } else {
                    val
                };
            }
        }
        _ => {}
    }
}

fn apply_array_elem_update(
    arr: &mut ZArray,
    exact: &mut bool,
    next_idx: &mut Option<i64>,
    val_z: &Z,
    key_z: &Z,
    cvs: &[Lattice],
    tmps: &HashMap<u32, Lattice>,
) {
    let val = lookup_const(val_z, cvs, tmps).filter(is_plain_const);
    match key_z {
        Z::Text(t) if t == "NEXT" => {
            if let Some(n) = *next_idx {
                if let Some(v) = val {
                    arr.make_mut().insert(ArrayKey::Int(n), v);
                } else {
                    *exact = false;
                    arr.make_mut().remove(&ArrayKey::Int(n));
                }
                *next_idx = n.checked_add(1);
            } else {
                *exact = false;
            }
        }
        _ => {
            if let Some(k) = lookup_const(key_z, cvs, tmps) {
                match k.kind() {
                    Kind::Int(n) => {
                        let ak = ArrayKey::Int(*n);
                        if let Some(v) = val {
                            arr.make_mut().insert(ak, v);
                        } else {
                            *exact = false;
                            arr.make_mut().remove(&ak);
                        }
                        if let Some(cur) = *next_idx {
                            if *n >= cur {
                                *next_idx = n.checked_add(1);
                            }
                        }
                    }
                    Kind::Str(s) => {
                        let ak = ArrayKey::from_zstr(s);
                        if let Some(v) = val {
                            arr.make_mut().insert(ak, v);
                        } else {
                            *exact = false;
                            arr.make_mut().remove(&ak);
                        }
                    }
                    _ => {
                        *exact = false;
                        *next_idx = None;
                    }
                }
            } else {
                *exact = false;
                *next_idx = None;
                // Unknown key may overwrite any existing element.
                *arr = ZArray::new();
            }
        }
    }
}

fn apply_assign_dim(
    cur: Lattice,
    key_z: &Z,
    rhs: Option<Value>,
    cvs: &[Lattice],
    tmps: &HashMap<u32, Lattice>,
) -> Lattice {
    let (mut arr, mut exact, mut next_idx) = match cur {
        Lattice::Undef => (ZArray::new(), true, Some(0)),
        Lattice::Const(v) => match v.kind() {
            Kind::Null | Kind::Bool(false) => (ZArray::new(), true, Some(0)),
            Kind::Array(a) => (a.clone(), true, Some(a.next_free_element())),
            _ => return Lattice::Bottom,
        },
        Lattice::Partial(a, n) => (a, false, n),
        _ => return Lattice::Bottom,
    };
    let key_is_append = matches!(key_z, Z::Unused) || matches!(key_z, Z::Text(t) if t == "NEXT");
    if key_is_append {
        if let Some(n) = next_idx {
            if let Some(v) = rhs {
                arr.make_mut().insert(ArrayKey::Int(n), v);
            } else {
                exact = false;
                arr.make_mut().remove(&ArrayKey::Int(n));
            }
            next_idx = n.checked_add(1);
        } else {
            exact = false;
        }
    } else if let Some(k) = lookup_const(key_z, cvs, tmps) {
        match k.kind() {
            Kind::Int(n) => {
                let ak = ArrayKey::Int(*n);
                if let Some(v) = rhs {
                    arr.make_mut().insert(ak, v);
                } else {
                    exact = false;
                    arr.make_mut().remove(&ak);
                }
                if let Some(cur_n) = next_idx {
                    if *n >= cur_n {
                        next_idx = n.checked_add(1);
                    }
                }
            }
            Kind::Str(s) => {
                let ak = ArrayKey::from_zstr(s);
                if let Some(v) = rhs {
                    arr.make_mut().insert(ak, v);
                } else {
                    exact = false;
                    arr.make_mut().remove(&ak);
                }
            }
            _ => return Lattice::Bottom,
        }
    } else {
        // Unknown key may overwrite anything in the array.
        return Lattice::Partial(ZArray::new(), None);
    }
    if exact {
        Lattice::Const(Value::Array(arr))
    } else {
        Lattice::Partial(arr, next_idx)
    }
}

fn is_plain_class_name(lc: &[u8], ctx: &ZOptCtx<'_>) -> bool {
    if lc == b"stdclass" {
        return true;
    }
    let Some(decl) = ctx.res.class_decl(lc) else {
        return false;
    };
    decl.parent.is_none()
        && decl.traits.is_empty()
        && decl.interfaces.is_empty()
        && decl.methods.is_empty()
        && decl
            .props
            .iter()
            .all(|p| p.hooks.is_none() && p.ty.is_none())
}

fn cv_escapes_as_obj(lines: &[ZLine], cv: u32, init_assign: usize) -> bool {
    for (idx, l) in lines.iter().enumerate() {
        if l.op == "NOP" || idx == init_assign {
            continue;
        }
        let is_prop_op = matches!(
            l.op,
            "ASSIGN_OBJ"
                | "ASSIGN_OBJ_OP"
                | "FETCH_OBJ_R"
                | "ISSET_ISEMPTY_PROP_OBJ"
                | "PRE_INC_OBJ"
                | "PRE_DEC_OBJ"
                | "POST_INC_OBJ"
                | "POST_DEC_OBJ"
        ) && l.op1.cv() == Some(cv)
            && l.op2.const_str().is_some();
        if is_prop_op {
            continue;
        }
        if l.op1.cv() == Some(cv) || l.op2.cv() == Some(cv) || l.res.cv() == Some(cv) {
            return true;
        }
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn sccp_eval_line(
    lines: &[ZLine],
    i: usize,
    ctx: &ZOptCtx<'_>,
    cvs: &mut [Lattice],
    tmps: &mut HashMap<u32, Lattice>,
    ref_cvs: &[bool],
    len: usize,
    inst_block: &[usize],
) -> (Vec<usize>, bool) {
    let l = &lines[i];
    let op = l.op;
    match op {
        "QM_ASSIGN" | "COPY_TMP" => {
            let v = lookup_lattice(&l.op1, cvs, tmps);
            set_res(l, v, cvs, tmps, ref_cvs);
        }
        "NEW" => {
            // Track plain class instantiation (`new stdClass` or plain script class).
            let plain = l
                .op1
                .const_str()
                .is_some_and(|s| is_plain_class_name(&s.as_bytes().to_ascii_lowercase(), ctx));
            let nxt = skip_nops(lines, i + 1);
            if plain
                && l.ext.trim() == "0"
                && nxt < len
                && matches!(lines[nxt].op, "DO_FCALL" | "DO_UCALL")
            {
                set_res(l, Lattice::PartialObj(ZArray::new()), cvs, tmps, ref_cvs);
            } else {
                set_res(l, Lattice::Bottom, cvs, tmps, ref_cvs);
            }
        }
        "ASSIGN" => {
            let mut v = lookup_lattice(&l.op2, cvs, tmps);
            if let Some(c) = l.op1.cv() {
                if matches!(v, Lattice::PartialObj(_)) && cv_escapes_as_obj(lines, c, i) {
                    v = Lattice::Bottom;
                }
                if let Some(slot) = cvs.get_mut(c as usize) {
                    *slot = if ref_cvs.get(c as usize).copied().unwrap_or(false) {
                        Lattice::Bottom
                    } else {
                        v.clone()
                    };
                }
            }
            set_res(l, v, cvs, tmps, ref_cvs);
        }
        "INIT_ARRAY" => {
            if l.ext.contains("(ref)") {
                set_res(l, Lattice::Bottom, cvs, tmps, ref_cvs);
            } else {
                let mut arr = ZArray::new();
                let mut exact = true;
                let mut next_idx: Option<i64> = Some(0);
                match (&l.op1, &l.op2) {
                    (Z::Unused, _) => {}
                    (val_z, Z::Text(t)) if t == "NEXT" => {
                        if let Some(v) = lookup_const(val_z, cvs, tmps).filter(is_plain_const) {
                            let _ = arr.make_mut().push(v);
                        } else {
                            exact = false;
                        }
                        next_idx = Some(1);
                    }
                    (val_z, key_z) => {
                        if let Some(k) = lookup_const(key_z, cvs, tmps) {
                            if let Some(v) = lookup_const(val_z, cvs, tmps).filter(is_plain_const) {
                                if !insert_const_array_elem(&mut arr, &k, &v) {
                                    exact = false;
                                }
                            } else {
                                exact = false;
                            }
                            next_idx = match k.kind() {
                                Kind::Int(n) => n.checked_add(1).map(|m| m.max(0)),
                                _ => Some(0),
                            };
                        } else {
                            exact = false;
                            next_idx = None;
                        }
                    }
                }
                let lat = if exact {
                    Lattice::Const(Value::Array(arr))
                } else {
                    Lattice::Partial(arr, next_idx)
                };
                set_res(l, lat, cvs, tmps, ref_cvs);
            }
        }
        "ADD_ARRAY_ELEMENT" => {
            if l.ext.contains("(ref)") {
                set_res(l, Lattice::Bottom, cvs, tmps, ref_cvs);
            } else {
                let cur = lookup_lattice(&l.res, cvs, tmps);
                let updated = match cur {
                    Lattice::Const(v) => {
                        if let Kind::Array(a) = v.kind() {
                            let mut arr = a.clone();
                            let mut exact = true;
                            let mut next_idx = Some(arr.next_free_element());
                            apply_array_elem_update(
                                &mut arr,
                                &mut exact,
                                &mut next_idx,
                                &l.op1,
                                &l.op2,
                                cvs,
                                tmps,
                            );
                            if exact {
                                Lattice::Const(Value::Array(arr))
                            } else {
                                Lattice::Partial(arr, next_idx)
                            }
                        } else {
                            Lattice::Bottom
                        }
                    }
                    Lattice::Partial(mut arr, mut next_idx) => {
                        let mut exact = false;
                        apply_array_elem_update(
                            &mut arr,
                            &mut exact,
                            &mut next_idx,
                            &l.op1,
                            &l.op2,
                            cvs,
                            tmps,
                        );
                        Lattice::Partial(arr, next_idx)
                    }
                    _ => Lattice::Bottom,
                };
                set_res(l, updated, cvs, tmps, ref_cvs);
            }
        }
        "ASSIGN_DIM" => {
            let nxt = skip_nops(lines, i + 1);
            let rhs = (nxt < len && lines[nxt].op == "OP_DATA")
                .then(|| lookup_const(&lines[nxt].op1, cvs, tmps).filter(is_plain_const))
                .flatten();
            if let Some(c) = l.op1.cv() {
                if !ref_cvs.get(c as usize).copied().unwrap_or(false) {
                    let cur = cvs.get(c as usize).cloned().unwrap_or(Lattice::Bottom);
                    let updated = apply_assign_dim(cur, &l.op2, rhs, cvs, tmps);
                    if let Some(slot) = cvs.get_mut(c as usize) {
                        *slot = updated;
                    }
                } else if let Some(slot) = cvs.get_mut(c as usize) {
                    *slot = Lattice::Bottom;
                }
            }
            set_res(l, Lattice::Bottom, cvs, tmps, ref_cvs);
        }
        "ASSIGN_OBJ" => {
            let nxt = skip_nops(lines, i + 1);
            let rhs = (nxt < len && lines[nxt].op == "OP_DATA")
                .then(|| lookup_const(&lines[nxt].op1, cvs, tmps).filter(is_plain_const))
                .flatten();
            if let Some(c) = l.op1.cv() {
                let cur = cvs.get(c as usize).cloned().unwrap_or(Lattice::Bottom);
                let updated = match (
                    cur,
                    lookup_const(&l.op2, cvs, tmps).and_then(|v| v.as_str().cloned()),
                ) {
                    (Lattice::PartialObj(mut props), Some(prop)) => {
                        let k = ArrayKey::Str(prop);
                        if let Some(v) = rhs {
                            props.make_mut().insert(k, v);
                        } else {
                            props.make_mut().remove(&k);
                        }
                        Lattice::PartialObj(props)
                    }
                    _ => Lattice::Bottom,
                };
                if let Some(slot) = cvs.get_mut(c as usize) {
                    *slot = updated;
                }
            }
            set_res(l, Lattice::Bottom, cvs, tmps, ref_cvs);
        }
        "ASSIGN_OBJ_OP" => {
            let nxt = skip_nops(lines, i + 1);
            let rhs = (nxt < len && lines[nxt].op == "OP_DATA")
                .then(|| lookup_const(&lines[nxt].op1, cvs, tmps))
                .flatten();
            if let Some(c) = l.op1.cv() {
                let cur = cvs.get(c as usize).cloned().unwrap_or(Lattice::Bottom);
                let sub = l.ext.trim().trim_start_matches('(').trim_end_matches(')');
                let updated = match (
                    cur,
                    lookup_const(&l.op2, cvs, tmps).and_then(|v| v.as_str().cloned()),
                ) {
                    (Lattice::PartialObj(mut props), Some(prop)) => {
                        let k = ArrayKey::Str(prop);
                        let folded = props
                            .get(&k)
                            .zip(rhs.as_ref())
                            .and_then(|(a, b)| fold_bin_zop(sub, a, b))
                            .filter(is_plain_const);
                        if let Some(v) = folded {
                            props.make_mut().insert(k, v);
                        } else {
                            props.make_mut().remove(&k);
                        }
                        Lattice::PartialObj(props)
                    }
                    _ => Lattice::Bottom,
                };
                if let Some(slot) = cvs.get_mut(c as usize) {
                    *slot = updated;
                }
            }
            set_res(l, Lattice::Bottom, cvs, tmps, ref_cvs);
        }
        "PRE_INC_OBJ" | "PRE_DEC_OBJ" | "POST_INC_OBJ" | "POST_DEC_OBJ" => {
            let is_inc = matches!(op, "PRE_INC_OBJ" | "POST_INC_OBJ");
            let is_pre = matches!(op, "PRE_INC_OBJ" | "PRE_DEC_OBJ");
            let mut ret_lat = Lattice::Bottom;
            if let Some(c) = l.op1.cv() {
                let cur = cvs.get(c as usize).cloned().unwrap_or(Lattice::Bottom);
                let updated = match (
                    cur,
                    lookup_const(&l.op2, cvs, tmps).and_then(|v| v.as_str().cloned()),
                ) {
                    (Lattice::PartialObj(mut props), Some(prop)) => {
                        let k = ArrayKey::Str(prop);
                        if let Some(v) = props.get(&k).cloned() {
                            if let Kind::Int(n) = v.kind() {
                                let next = if is_inc {
                                    n.checked_add(1).map(Value::Int)
                                } else {
                                    n.checked_sub(1).map(Value::Int)
                                };
                                if let Some(nv) = next {
                                    ret_lat = Lattice::Const(if is_pre { nv.clone() } else { v });
                                    props.make_mut().insert(k, nv);
                                } else {
                                    props.make_mut().remove(&k);
                                }
                            } else {
                                props.make_mut().remove(&k);
                            }
                        }
                        Lattice::PartialObj(props)
                    }
                    _ => Lattice::Bottom,
                };
                if let Some(slot) = cvs.get_mut(c as usize) {
                    *slot = updated;
                }
            }
            set_res(l, ret_lat, cvs, tmps, ref_cvs);
        }
        "COALESCE" => {
            let tgt = match l.op2 {
                Z::ZLabel(t) => Some(inst_block[(t as usize).min(len)]),
                _ => None,
            };
            let fall = inst_block[(i + 1).min(len)];
            match lookup_lattice(&l.op1, cvs, tmps) {
                Lattice::Undef => {
                    // Always null/undef -> never jumps to target, falls through!
                    return (vec![fall], true);
                }
                Lattice::Const(v) if v.is_null() => {
                    return (vec![fall], true);
                }
                Lattice::Const(v) => {
                    set_res(l, Lattice::Const(v), cvs, tmps, ref_cvs);
                    return (tgt.into_iter().collect(), true);
                }
                _ => {
                    set_res(l, Lattice::Bottom, cvs, tmps, ref_cvs);
                    let mut out = vec![fall];
                    if let Some(tb) = tgt {
                        if tb != fall {
                            out.push(tb);
                        }
                    }
                    return (out, true);
                }
            }
        }
        "ASSIGN_OP" => {
            let sub = l.ext.trim().trim_start_matches('(').trim_end_matches(')');
            let res_val = match (
                lookup_const(&l.op1, cvs, tmps),
                lookup_const(&l.op2, cvs, tmps),
            ) {
                (Some(a), Some(b)) => {
                    fold_bin_zop(sub, &a, &b).map_or(Lattice::Bottom, Lattice::Const)
                }
                _ => Lattice::Bottom,
            };
            if let Some(c) = l.op1.cv() {
                if let Some(slot) = cvs.get_mut(c as usize) {
                    *slot = if ref_cvs.get(c as usize).copied().unwrap_or(false) {
                        Lattice::Bottom
                    } else {
                        res_val.clone()
                    };
                }
            }
            set_res(l, res_val, cvs, tmps, ref_cvs);
        }
        "PRE_INC" | "PRE_DEC" | "POST_INC" | "POST_DEC" => {
            let is_inc = matches!(op, "PRE_INC" | "POST_INC");
            let is_pre = matches!(op, "PRE_INC" | "PRE_DEC");
            let (new_v, ret_v) = match lookup_const(&l.op1, cvs, tmps) {
                Some(v) => match v.kind() {
                    Kind::Int(n) => {
                        let next = if is_inc {
                            n.checked_add(1).map(Value::Int)
                        } else {
                            n.checked_sub(1).map(Value::Int)
                        };
                        match next {
                            Some(nv) => (
                                Lattice::Const(nv.clone()),
                                Lattice::Const(if is_pre { nv } else { v }),
                            ),
                            None => (Lattice::Bottom, Lattice::Bottom),
                        }
                    }
                    _ => (Lattice::Bottom, Lattice::Bottom),
                },
                None => (Lattice::Bottom, Lattice::Bottom),
            };
            if let Some(c) = l.op1.cv() {
                if let Some(slot) = cvs.get_mut(c as usize) {
                    *slot = if ref_cvs.get(c as usize).copied().unwrap_or(false) {
                        Lattice::Bottom
                    } else {
                        new_v
                    };
                }
            }
            set_res(l, ret_v, cvs, tmps, ref_cvs);
        }
        "UNSET_CV" => {
            if let Some(c) = l.op1.cv() {
                if let Some(slot) = cvs.get_mut(c as usize) {
                    *slot = if ref_cvs.get(c as usize).copied().unwrap_or(false) {
                        Lattice::Bottom
                    } else {
                        Lattice::Undef
                    };
                }
            }
        }
        "ASSIGN_DIM_OP" | "ASSIGN_REF" | "UNSET_DIM" | "UNSET_OBJ" | "BIND_STATIC"
        | "BIND_GLOBAL" | "FETCH_DIM_W" | "FETCH_DIM_RW" | "FETCH_DIM_UNSET" | "FETCH_OBJ_W"
        | "FETCH_OBJ_RW" | "FETCH_OBJ_UNSET" => {
            if let Some(c) = l.op1.cv() {
                if let Some(slot) = cvs.get_mut(c as usize) {
                    *slot = Lattice::Bottom;
                }
            }
            set_res(l, Lattice::Bottom, cvs, tmps, ref_cvs);
        }
        "ADD"
        | "SUB"
        | "MUL"
        | "DIV"
        | "MOD"
        | "SL"
        | "SR"
        | "CONCAT"
        | "FAST_CONCAT"
        | "BW_OR"
        | "BW_AND"
        | "BW_XOR"
        | "POW"
        | "BOOL_XOR"
        | "IS_IDENTICAL"
        | "IS_NOT_IDENTICAL"
        | "IS_EQUAL"
        | "IS_NOT_EQUAL"
        | "IS_SMALLER"
        | "IS_SMALLER_OR_EQUAL"
        | "SPACESHIP" => {
            let v = match (
                lookup_const(&l.op1, cvs, tmps),
                lookup_const(&l.op2, cvs, tmps),
            ) {
                (Some(a), Some(b)) => {
                    fold_bin_zop(op, &a, &b).map_or(Lattice::Bottom, Lattice::Const)
                }
                _ => Lattice::Bottom,
            };
            set_res(l, v, cvs, tmps, ref_cvs);
        }
        "BOOL" | "BOOL_NOT" | "BW_NOT" | "CAST" | "STRLEN" | "COUNT" | "GET_TYPE"
        | "TYPE_CHECK" => {
            let v = lookup_const(&l.op1, cvs, tmps)
                .and_then(|a| fold_unary_zop(op, &l.ext, &a))
                .map_or(Lattice::Bottom, Lattice::Const);
            set_res(l, v, cvs, tmps, ref_cvs);
        }
        "FETCH_DIM_R" | "FETCH_LIST_R" => {
            let v = lookup_const(&l.op2, cvs, tmps)
                .and_then(|k| match lookup_lattice(&l.op1, cvs, tmps) {
                    Lattice::Const(c) => fold_fetch_dim(&c, &k, op == "FETCH_LIST_R"),
                    Lattice::Partial(a, _) => {
                        fold_fetch_dim(&Value::Array(a), &k, op == "FETCH_LIST_R")
                    }
                    _ => None,
                })
                .map_or(Lattice::Bottom, Lattice::Const);
            set_res(l, v, cvs, tmps, ref_cvs);
        }
        "FETCH_OBJ_R" => {
            let v = lookup_const(&l.op2, cvs, tmps)
                .and_then(|k| k.as_str().cloned())
                .and_then(|prop| match lookup_lattice(&l.op1, cvs, tmps) {
                    Lattice::PartialObj(props) => props.get(&ArrayKey::Str(prop)).cloned(),
                    _ => None,
                })
                .filter(is_plain_const)
                .map_or(Lattice::Bottom, Lattice::Const);
            set_res(l, v, cvs, tmps, ref_cvs);
        }
        "JMP" => {
            if let Z::ZLabel(t) = l.op1 {
                return (vec![inst_block[(t as usize).min(len)]], true);
            }
            return (Vec::new(), true);
        }
        "JMPZ" | "JMPNZ" => {
            let is_z = op == "JMPZ";
            let tgt = match l.op2 {
                Z::ZLabel(t) => Some(inst_block[(t as usize).min(len)]),
                _ => None,
            };
            let fall = inst_block[(i + 1).min(len)];
            if let Some(c) = lookup_const(&l.op1, cvs, tmps) {
                if let Some(truth) = const_truthiness(&c) {
                    let take = if is_z { !truth } else { truth };
                    return (
                        if take {
                            tgt.into_iter().collect()
                        } else {
                            vec![fall]
                        },
                        true,
                    );
                }
            }
            let mut out = vec![fall];
            if let Some(tb) = tgt {
                if tb != fall {
                    out.push(tb);
                }
            }
            return (out, true);
        }
        "RETURN" | "RETURN_BY_REF" | "GENERATOR_RETURN" | "THROW" | "EXIT" | "MATCH_ERROR"
        | "FAST_RET" => {
            return (Vec::new(), true);
        }
        _ => {
            set_res(l, Lattice::Bottom, cvs, tmps, ref_cvs);
            let mut succs = Vec::new();
            let mut has_jmp = false;
            for tgt in l.targets() {
                if let Z::ZLabel(t) = tgt {
                    has_jmp = true;
                    succs.push(inst_block[(*t as usize).min(len)]);
                }
            }
            if has_jmp {
                if !ends_flow(op) {
                    succs.push(inst_block[(i + 1).min(len)]);
                }
                return (succs, true);
            }
        }
    }
    (Vec::new(), false)
}

fn ends_flow(op: &str) -> bool {
    matches!(
        op,
        "JMP"
            | "RETURN"
            | "RETURN_BY_REF"
            | "GENERATOR_RETURN"
            | "THROW"
            | "EXIT"
            | "MATCH_ERROR"
            | "MATCH"
            | "FAST_RET"
    )
}

/// Removes unreachable instructions (including trailing `VERIFY_RETURN_TYPE` +
/// `RETURN null` after an unconditional `RETURN`).
fn drop_unreachable(lines: &mut [ZLine], try_targets: &[usize]) -> bool {
    let len = lines.len();
    if len == 0 {
        return false;
    }
    let mut leaders = vec![false; len + 1];
    leaders[0] = true;
    for &t in try_targets {
        if t <= len {
            leaders[t] = true;
        }
    }
    for (i, l) in lines.iter().enumerate() {
        if l.op == "NOP" {
            continue;
        }
        let mut branches = false;
        for tgt in l.targets() {
            if let Z::ZLabel(t) = tgt {
                branches = true;
                if (*t as usize) <= len {
                    leaders[*t as usize] = true;
                }
            }
        }
        if branches || ends_flow(l.op) {
            leaders[i + 1] = true;
        }
    }
    let mut starts = Vec::new();
    for i in 0..len {
        if leaders[i] {
            starts.push(i);
        }
    }
    starts.push(len);
    let nb = starts.len() - 1;
    let mut inst_block = vec![0usize; len + 1];
    for b in 0..nb {
        for k in starts[b]..starts[b + 1] {
            inst_block[k] = b;
        }
    }
    inst_block[len] = nb;

    let mut reachable = vec![false; nb];
    let mut wl = vec![0usize];
    reachable[0] = true;
    for &t in try_targets {
        if t < len {
            let tb = inst_block[t];
            if !reachable[tb] {
                reachable[tb] = true;
                wl.push(tb);
            }
        }
    }
    while let Some(b) = wl.pop() {
        let (bs, be) = (starts[b], starts[b + 1]);
        let mut fell_through = true;
        for i in bs..be {
            let l = &lines[i];
            if l.op == "NOP" {
                continue;
            }
            for tgt in l.targets() {
                if let Z::ZLabel(t) = tgt {
                    let tb = inst_block[(*t as usize).min(len)];
                    if tb < nb && !reachable[tb] {
                        reachable[tb] = true;
                        wl.push(tb);
                    }
                }
            }
            if ends_flow(l.op) {
                fell_through = false;
                break;
            }
        }
        if fell_through && b + 1 < nb && !reachable[b + 1] {
            reachable[b + 1] = true;
            wl.push(b + 1);
        }
    }

    let mut changed = false;
    for b in 0..nb {
        let (bs, be) = (starts[b], starts[b + 1]);
        if !reachable[b] {
            for l in &mut lines[bs..be] {
                if l.op != "NOP" && !matches!(l.op, "DECLARE_FUNCTION" | "DECLARE_CLASS") {
                    *l = ZLine::new("NOP");
                    changed = true;
                }
            }
        } else {
            // Also strip instructions after an unconditional terminator inside a live block.
            let mut dead = false;
            for l in &mut lines[bs..be] {
                if l.op == "NOP" {
                    continue;
                }
                if dead {
                    if !matches!(l.op, "DECLARE_FUNCTION" | "DECLARE_CLASS") {
                        *l = ZLine::new("NOP");
                        changed = true;
                    }
                } else if ends_flow(l.op) {
                    dead = true;
                }
            }
        }
    }
    changed
}

/// The DFA pass: `zend_dfa_optimize_op_array` on the SSA form
/// ([`super::ssa::run_dfa`]); where the DFA pass does not analyse the op
/// array, pass 14 is Dead Code Elimination on `ZLine`s (dead temporaries,
/// unused side-effect results, dead local CV assignments in functions
/// without dynamic var access).
fn dfa_pass(lines: &mut [ZLine], ctx: &ZOptCtx<'_>, level: u32) -> bool {
    if let Some(changed) = super::ssa::run_dfa(lines, ctx, level) {
        return changed;
    }
    if level & PASS_14 == 0 {
        return false;
    }
    let mut changed = false;
    let tmp_uses = count_tmp_uses(lines);

    // 1. Dead temporary instructions, dead CHECK_VAR on parameters, & unused results.
    for i in 0..lines.len() {
        let op = lines[i].op;
        if op == "NOP" {
            continue;
        }
        if op == "CHECK_VAR" {
            if let Some(c) = lines[i].op1.cv() {
                if (c as usize) < ctx.func.params.len() {
                    lines[i] = ZLine::new("NOP");
                    changed = true;
                    continue;
                }
            }
        }
        // Dead `T = INIT_ARRAY ...; T = ADD_ARRAY_ELEMENT ...; FREE T` (`sccp_005`),
        // only when all elements are plain constants or CVs (not refcounted call
        // results like `array_map_foreach_optimization_004`).
        if op == "INIT_ARRAY"
            && !lines[i].ext.contains("(ref)")
            && matches!(lines[i].op1, Z::Unused | Z::Const(_) | Z::Cv(_))
        {
            if let Some(t) = lines[i].res.tmp() {
                let mut chain = vec![i];
                let mut dead = true;
                for (k, l) in lines.iter().enumerate() {
                    if k == i || l.op == "NOP" {
                        continue;
                    }
                    if l.op == "ADD_ARRAY_ELEMENT"
                        && l.res.tmp() == Some(t)
                        && !l.ext.contains("(ref)")
                        && matches!(l.op1, Z::Const(_) | Z::Cv(_))
                        && matches!(l.op2, Z::Const(_) | Z::Cv(_) | Z::Text(_))
                    {
                        chain.push(k);
                    } else if l.op == "FREE" && l.op1.tmp() == Some(t) && !l.free_on_return {
                        chain.push(k);
                    } else if l.op1.tmp() == Some(t)
                        || l.op2.tmp() == Some(t)
                        || l.res.tmp() == Some(t)
                    {
                        dead = false;
                        break;
                    }
                }
                if dead {
                    for k in chain {
                        lines[k] = ZLine::new("NOP");
                    }
                    changed = true;
                    continue;
                }
            }
        }
        if let Some(t) = lines[i].res.tmp() {
            if tmp_uses.get(&t).copied().unwrap_or(0) == 0 {
                if is_pure_op(op)
                    || (is_pure_on_known(op)
                        && !ctx.is_main
                        && op_inputs_scalar_or_const(&lines[i], ctx))
                {
                    lines[i] = ZLine::new("NOP");
                    changed = true;
                } else if matches!(
                    op,
                    "ASSIGN"
                        | "ASSIGN_OP"
                        | "ASSIGN_DIM"
                        | "ASSIGN_DIM_OP"
                        | "ASSIGN_OBJ"
                        | "ASSIGN_OBJ_OP"
                        | "ASSIGN_STATIC_PROP"
                        | "ASSIGN_STATIC_PROP_OP"
                        | "ASSIGN_REF"
                        | "PRE_INC"
                        | "PRE_DEC"
                        | "POST_INC"
                        | "POST_DEC"
                ) {
                    lines[i].res = Z::Unused;
                    lines[i].res_var = false;
                    changed = true;
                }
            }
        }
    }

    // 2. Dead local CV assignments, dead non-escaping arrays, and dead
    // non-escaping plain objects in non-main functions without dynamic var access.
    if !ctx.is_main && !ctx.has_try && !has_dynamic_var_access(lines) {
        let mut read_cvs = vec![false; ctx.ncv];
        let mut bound_cvs = vec![false; ctx.ncv];
        for i in 0..ctx.func.params.len().min(ctx.ncv) {
            bound_cvs[i] = true;
        }
        for u in &ctx.func.uses {
            if (u.cv as usize) < ctx.ncv {
                bound_cvs[u.cv as usize] = true;
            }
        }
        if ctx.func.flags & flags::ARROW != 0 {
            for b in &mut bound_cvs {
                *b = true;
            }
        }
        // First identify CVs that are ONLY ever initialized to a local array or
        // plain object (`stdClass` / plain script class with no destructor).
        let mut is_local_arr_or_obj = vec![false; ctx.ncv];
        let mut has_other_init = vec![false; ctx.ncv];
        for _ in 0..3 {
            for i in 0..lines.len() {
                match lines[i].op {
                    "INIT_ARRAY" => {
                        if let Some(c) = lines[i].res.cv() {
                            if (c as usize) < ctx.ncv && !bound_cvs[c as usize] {
                                is_local_arr_or_obj[c as usize] = true;
                            }
                        }
                    }
                    "ASSIGN_DIM" => {
                        if let Some(c) = lines[i].op1.cv() {
                            if (c as usize) < ctx.ncv && !bound_cvs[c as usize] {
                                is_local_arr_or_obj[c as usize] = true;
                            }
                        }
                    }
                    "ASSIGN" => {
                        if let Some(c) = lines[i].op1.cv() {
                            if (c as usize) < ctx.ncv && !bound_cvs[c as usize] {
                                let is_arr_or_plain_obj = matches!(&lines[i].op2, Z::Const(v) if v.as_array().is_some())
                                    || lines[i].op2.cv().is_some_and(|src_c| {
                                        (src_c as usize) < ctx.ncv
                                            && is_local_arr_or_obj[src_c as usize]
                                            && !has_other_init[src_c as usize]
                                    })
                                    || lines[i].op2.tmp().is_some_and(|t| {
                                        lines[..i].iter().any(|l| {
                                            (l.op == "NEW"
                                                && l.res.tmp() == Some(t)
                                                && l.ext.trim() == "0"
                                                && l.op1.const_str().is_some_and(|s| {
                                                    is_plain_class_name(
                                                        &s.as_bytes().to_ascii_lowercase(),
                                                        ctx,
                                                    )
                                                }))
                                                || (l.op == "INIT_ARRAY" && l.res.tmp() == Some(t))
                                        })
                                    });
                                if is_arr_or_plain_obj {
                                    is_local_arr_or_obj[c as usize] = true;
                                } else {
                                    has_other_init[c as usize] = true;
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        for c in 0..ctx.ncv {
            if has_other_init[c] {
                is_local_arr_or_obj[c] = false;
            }
        }
        for l in lines.iter() {
            if l.op == "NOP" {
                continue;
            }
            // Any read of a CV marks it live. `ASSIGN_DIM`/`ASSIGN_OBJ`/
            // `ASSIGN_OBJ_OP`/`PRE_INC_OBJ` on a proven local array/plain-object
            // CV are write-only (no destructor or magic side effect).
            let op1_is_write_only = matches!(l.op, "ASSIGN" | "UNSET_CV")
                || (matches!(
                    l.op,
                    "ASSIGN_DIM"
                        | "ASSIGN_OBJ"
                        | "ASSIGN_OBJ_OP"
                        | "PRE_INC_OBJ"
                        | "PRE_DEC_OBJ"
                        | "POST_INC_OBJ"
                        | "POST_DEC_OBJ"
                ) && l
                    .op1
                    .cv()
                    .is_some_and(|c| (c as usize) < ctx.ncv && is_local_arr_or_obj[c as usize]));
            if !op1_is_write_only {
                if let Some(c) = l.op1.cv() {
                    if (c as usize) < ctx.ncv {
                        read_cvs[c as usize] = true;
                    }
                }
            }
            if let Some(c) = l.op2.cv() {
                if (c as usize) < ctx.ncv {
                    read_cvs[c as usize] = true;
                }
            }
        }
        // Eliminate dead writes to unread local CVs (including dead `ASSIGN_DIM`,
        // `ASSIGN_OBJ`, `INIT_ARRAY`, and `NEW plain_class` + `DO_FCALL`).
        for i in 0..lines.len() {
            let op = lines[i].op;
            if op == "ASSIGN" && matches!(lines[i].res, Z::Unused) {
                if let Some(c) = lines[i].op1.cv() {
                    if (c as usize) < ctx.ncv && !read_cvs[c as usize] && !bound_cvs[c as usize] {
                        match &lines[i].op2 {
                            Z::Const(v) if is_plain_const(v) => {
                                lines[i] = ZLine::new("NOP");
                                changed = true;
                            }
                            Z::Tmp(t) => {
                                let t = *t;
                                let tv = lines[i].op2_var;
                                // If `t` came from `NEW 0 plain_class; DO_FCALL`, drop all three!
                                if is_local_arr_or_obj[c as usize] {
                                    let mut dropped_new = false;
                                    for k in (0..i).rev() {
                                        if lines[k].op == "NEW" && lines[k].res.tmp() == Some(t) {
                                            let nxt = skip_nops(lines, k + 1);
                                            if nxt < i
                                                && matches!(lines[nxt].op, "DO_FCALL" | "DO_UCALL")
                                            {
                                                lines[k] = ZLine::new("NOP");
                                                lines[nxt] = ZLine::new("NOP");
                                                lines[i] = ZLine::new("NOP");
                                                dropped_new = true;
                                            }
                                            break;
                                        }
                                    }
                                    if dropped_new {
                                        changed = true;
                                        continue;
                                    }
                                }
                                let mut f = ZLine::new("FREE").a(Z::Tmp(t));
                                f.op1_var = tv;
                                lines[i] = f;
                                changed = true;
                            }
                            Z::Cv(_) => {
                                lines[i] = ZLine::new("NOP");
                                changed = true;
                            }
                            _ => {}
                        }
                    }
                }
            } else if op == "INIT_ARRAY" {
                if let Some(c) = lines[i].res.cv() {
                    if (c as usize) < ctx.ncv && !read_cvs[c as usize] && !bound_cvs[c as usize] {
                        lines[i] = ZLine::new("NOP");
                        changed = true;
                    }
                }
            } else if matches!(op, "ASSIGN_DIM" | "ASSIGN_OBJ" | "ASSIGN_OBJ_OP")
                && matches!(lines[i].res, Z::Unused)
            {
                if let Some(c) = lines[i].op1.cv() {
                    if (c as usize) < ctx.ncv
                        && !read_cvs[c as usize]
                        && !bound_cvs[c as usize]
                        && is_local_arr_or_obj[c as usize]
                    {
                        let nxt = skip_nops(lines, i + 1);
                        if nxt < lines.len() && lines[nxt].op == "OP_DATA" {
                            lines[i] = ZLine::new("NOP");
                            if let Z::Tmp(t) = lines[nxt].op1 {
                                let tv = lines[nxt].op1_var;
                                let mut f = ZLine::new("FREE").a(Z::Tmp(t));
                                f.op1_var = tv;
                                lines[nxt] = f;
                            } else {
                                lines[nxt] = ZLine::new("NOP");
                            }
                            changed = true;
                        }
                    }
                }
            } else if matches!(
                op,
                "PRE_INC_OBJ" | "PRE_DEC_OBJ" | "POST_INC_OBJ" | "POST_DEC_OBJ"
            ) && matches!(lines[i].res, Z::Unused)
            {
                if let Some(c) = lines[i].op1.cv() {
                    if (c as usize) < ctx.ncv
                        && !read_cvs[c as usize]
                        && !bound_cvs[c as usize]
                        && is_local_arr_or_obj[c as usize]
                    {
                        lines[i] = ZLine::new("NOP");
                        changed = true;
                    }
                }
            }
        }

        // Drop dead `ASSIGN CV Const` immediately before `RETURN` (not reading `CV`,
        // e.g. `coalesce.phpt`: `T1 = COALESCE CV0 0001; ASSIGN CV0 true; RETURN true`).
        for i in 0..lines.len() {
            if lines[i].op == "ASSIGN"
                && matches!(lines[i].res, Z::Unused)
                && matches!(&lines[i].op2, Z::Const(v) if is_plain_const(v))
            {
                if let Some(c) = lines[i].op1.cv() {
                    if (c as usize) < ctx.ncv && !bound_cvs[c as usize] {
                        let nxt = skip_nops(lines, i + 1);
                        if nxt < lines.len()
                            && lines[nxt].op == "RETURN"
                            && lines[nxt].op1.cv() != Some(c)
                        {
                            lines[i] = ZLine::new("NOP");
                            changed = true;
                        }
                    }
                }
            }
        }

        // Also drop overwritten dead local CV / array writes before a dominating
        // unconditional `ASSIGN CV = ...` in the same basic block (`dce_004`, `dce_008`, `jmp_001`)!
        let targets = jump_target_set(lines, &ctx.try_targets);
        for i in 0..lines.len() {
            if lines[i].op == "ASSIGN" && matches!(lines[i].res, Z::Unused) {
                if let Some(c) = lines[i].op1.cv() {
                    if (c as usize) < ctx.ncv
                        && !bound_cvs[c as usize]
                        && lines[i].op2.cv() != Some(c)
                    {
                        let mut k = i;
                        let mut dead_ops = Vec::new();
                        let mut ok = false;
                        while k > 0 {
                            if targets.contains(&k) {
                                break;
                            }
                            k -= 1;
                            let l = &lines[k];
                            if l.op == "NOP" {
                                continue;
                            }
                            if ends_flow(l.op) || l.targets().next().is_some() {
                                break;
                            }
                            if l.op == "OP_DATA" {
                                if l.op1.cv() == Some(c) {
                                    break;
                                }
                                continue;
                            }
                            if l.op == "ASSIGN_DIM"
                                && l.op1.cv() == Some(c)
                                && matches!(l.res, Z::Unused)
                                && l.op2.cv() != Some(c)
                            {
                                let nxt = skip_nops(lines, k + 1);
                                if nxt < i && lines[nxt].op == "OP_DATA" {
                                    dead_ops.push((k, Some(nxt)));
                                    continue;
                                }
                                break;
                            }
                            if l.op == "INIT_ARRAY"
                                && l.res.cv() == Some(c)
                                && l.op1.cv() != Some(c)
                                && l.op2.cv() != Some(c)
                            {
                                dead_ops.push((k, None));
                                ok = true;
                                break;
                            }
                            if l.op == "ASSIGN"
                                && l.op1.cv() == Some(c)
                                && matches!(l.res, Z::Unused)
                            {
                                if matches!(&l.op2, Z::Const(v) if is_plain_const(v)) {
                                    dead_ops.push((k, None));
                                    ok = true;
                                    break;
                                }
                                if let Some(t) = l.op2.tmp() {
                                    // `T = INIT_ARRAY ...; ASSIGN CV T` (`dce_004`)!
                                    if let Some(init_k) = (0..k).rev().find(|&m| {
                                        lines[m].op == "INIT_ARRAY"
                                            && lines[m].res.tmp() == Some(t)
                                            && !lines[m].ext.contains("(ref)")
                                    }) {
                                        dead_ops.push((k, None));
                                        dead_ops.push((init_k, None));
                                        ok = true;
                                        break;
                                    }
                                }
                                break;
                            }
                            if l.op1.cv() == Some(c)
                                || l.op2.cv() == Some(c)
                                || l.res.cv() == Some(c)
                            {
                                break;
                            }
                        }
                        if ok && !dead_ops.is_empty() {
                            for (di, od) in dead_ops {
                                lines[di] = ZLine::new("NOP");
                                if let Some(od) = od {
                                    if let Z::Tmp(t) = lines[od].op1 {
                                        let tv = lines[od].op1_var;
                                        let mut f = ZLine::new("FREE").a(Z::Tmp(t));
                                        f.op1_var = tv;
                                        lines[od] = f;
                                    } else {
                                        lines[od] = ZLine::new("NOP");
                                    }
                                }
                            }
                            changed = true;
                        }
                    }
                }
            }
        }
    }

    changed
}

fn op_inputs_scalar_or_const(l: &ZLine, ctx: &ZOptCtx<'_>) -> bool {
    let ok_z = |z: &Z| -> bool {
        match z {
            Z::Unused | Z::Const(_) => true,
            Z::Cv(c) => ctx
                .func
                .params
                .get(*c as usize)
                .and_then(|p| p.ty.as_ref())
                .is_some_and(|t| {
                    let bits = passes::decl_type(Some(t));
                    bits & (passes::ty::OBJECT | passes::ty::ARRAY | passes::ty::RESOURCE) == 0
                }),
            Z::Tmp(_) => true,
            _ => false,
        }
    };
    ok_z(&l.op1) && ok_z(&l.op2)
}
