// Derived from php-src Zend/Optimizer/zend_dump.c, Zend/Optimizer/zend_optimizer.c. Similarity metric to original: 20%
//   zend_dump.c: Copyright © The PHP Group and Contributors. Authors: Dmitry Stogov <dmitry@php.net>
//   zend_optimizer.c: Copyright © The PHP Group and Contributors. Authors: Andi Gutmans <andi@php.net>, Zeev Suraski <zeev@php.net>, Stanislav Malyshev <stas@zend.com>, Dmitry Stogov <dmitry@php.net>
// Rust port: Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// SPDX-License-Identifier: BSD-3-Clause
//! Opcode array disassembler in `zend_dump.c` style.
//!
//! `opcache.opt_debug_level` with `ZEND_DUMP_AFTER_OPTIMIZER` (`0x20000`)
//! prints every op array of a compiled script the way php-src's
//! `zend_dump_op_array` (`Zend/Optimizer/zend_dump.c`) does after
//! `zend_optimize_script` (`Zend/Optimizer/zend_optimizer.c`): the op
//! arrays in `zend_foreach_op_array` order, each lowered to the Zend
//! oplines php-src compiles for the same code ([`lower`]), with the
//! variable contractions of the DFA pass, `zend_optimizer_compact_vars`,
//! `zend_optimize_temporary_variables` and the live ranges
//! ([`passes`]). The DFA pass's own SSA dumps (`ZEND_DUMP_BEFORE_DFA_PASS`,
//! `ZEND_DUMP_AFTER_DFA_PASS`) are [`ssa`]'s.

mod lower_zend;
mod model;
mod passes;
mod ssa;
#[cfg(test)]
mod tests;
mod zopt;

pub use ssa::{dump_unit_dfa, DUMP_AFTER_DFA_PASS, DUMP_BEFORE_DFA_PASS};

use crate::class::ClassDecl;
use crate::compiler::{CompiledUnit, FunctionTable};
use crate::func::{flags, Fun, UserFunction};
use model::{StackOf, ZLine, Z};
use php_runtime::Kind;
use php_runtime::Value;
use std::collections::HashMap;
use std::rc::Rc;

/// `ZEND_DUMP_BEFORE_OPTIMIZER`.
pub const DUMP_BEFORE_OPTIMIZER: i64 = 1 << 16;
/// `ZEND_DUMP_AFTER_OPTIMIZER`.
pub const DUMP_AFTER_OPTIMIZER: i64 = 1 << 17;
/// `ZEND_DUMP_LINE_NUMBERS_PASSTHRU`: the "before optimizer" dump starts
/// each opline with its line (`ZEND_DUMP_LINE_NUMBERS`).
pub const DUMP_LINE_NUMBERS_PASSTHRU: i64 = 1 << 30;

/// One op array to dump.
struct Entry {
    /// `zend_dump_op_array_name`.
    name: Vec<u8>,
    func: Fun,
    is_main: bool,
    /// Lower-case name of the class scope.
    scope: Option<Vec<u8>>,
    /// The function decl indices this op array declares
    /// (`dynamic_func_defs`).
    dyn_defs: Vec<u32>,
}

/// The compiled variable names of `func` (`code.zend.vars`).
pub(crate) fn cv_names_of(func: &UserFunction) -> &[php_runtime::ZStr] {
    if let Some(oa) = func.code.zend.get() {
        return &oa.vars;
    }
    &func.code.cv_names
}

/// The function decls op array `func` declares itself
/// (`DECLARE_FUNCTION`, `DECLARE_LAMBDA_FUNCTION`), in decl order.
fn dyn_defs_of(func: &UserFunction) -> Vec<u32> {
    lower_zend::dyn_defs_of_zend(func)
}

/// Adds `func` and, recursively, the functions it declares
/// (`zend_foreach_op_array_helper`).
fn add_entry(
    out: &mut Vec<Entry>,
    name: Vec<u8>,
    func: Fun,
    is_main: bool,
    scope: Option<Vec<u8>>,
) {
    let dyn_defs = dyn_defs_of(&func);
    let nested: Vec<Fun> = {
        let table = func.code.decls.functions.borrow();
        dyn_defs
            .iter()
            .filter_map(|&i| table.get(i as usize).cloned())
            .collect()
    };
    out.push(Entry {
        name,
        func,
        is_main,
        scope: scope.clone(),
        dyn_defs,
    });
    for f in nested {
        let n = f.name.as_bytes().to_vec();
        add_entry(out, n, f, false, scope.clone());
    }
}

/// The op arrays of `unit` in `zend_foreach_op_array` order: the main
/// code, the script's functions, then each class's methods and property
/// hooks.
fn collect(unit: &CompiledUnit) -> Vec<Entry> {
    let mut out = Vec::new();
    add_entry(&mut out, b"$_main".to_vec(), unit.main.clone(), true, None);
    let functions: Vec<Fun> = {
        let table = unit.decls.functions.borrow();
        unit.hoisted_functions
            .iter()
            .filter_map(|&i| table.get(i as usize).cloned())
            .collect()
    };
    for f in functions {
        let n = f.name.as_bytes().to_vec();
        add_entry(&mut out, n, f, false, None);
    }
    let classes: Vec<Rc<ClassDecl>> = unit.decls.classes.borrow().clone();
    for c in classes {
        let lc = c.name.as_bytes().to_ascii_lowercase();
        for m in &c.methods {
            if m.flags & flags::ABSTRACT != 0 || m.func.flags & flags::NO_BODY != 0 {
                continue;
            }
            let mut n = printable(c.name.as_bytes()).to_vec();
            n.extend_from_slice(b"::");
            n.extend_from_slice(m.name.as_bytes());
            add_entry(&mut out, n, m.func.clone(), false, Some(lc.clone()));
        }
        for p in &c.props {
            let Some(h) = &p.hooks else { continue };
            for (kind, f) in [("get", &h.get), ("set", &h.set)] {
                let Some(f) = f else { continue };
                if f.flags & (flags::ABSTRACT | flags::NO_BODY) != 0 {
                    continue;
                }
                let mut n = printable(c.name.as_bytes()).to_vec();
                n.extend_from_slice(b"::$");
                n.extend_from_slice(p.name.as_bytes());
                n.extend_from_slice(b"::");
                n.extend_from_slice(kind.as_bytes());
                add_entry(&mut out, n, f.clone(), false, Some(lc.clone()));
            }
        }
    }
    out
}

/// A class name as `%s` prints it: an anonymous class's name ends at its
/// NUL byte (`zend_dump_op_array_name`).
fn printable(name: &[u8]) -> &[u8] {
    name.iter()
        .position(|&b| b == 0)
        .map_or(name, |end| &name[..end])
}

/// Gives each `INIT_FCALL` of the lowered `lines` of `e` the frame size
/// `zend_compile` stored (`zend_vm_calc_used_stack` of the callee as it was
/// compiled), in place of the one computed when the dump is written.
fn keep_compiled_frame_sizes(lines: &mut [ZLine], first_z: &[u32], e: &Entry) {
    let Some(oa) = e.func.code.zend.get() else {
        return;
    };
    for (i, o) in oa.block.ops().iter().enumerate() {
        if o.opcode != crate::zend_op::op::INIT_FCALL {
            continue;
        }
        let zi = first_z.get(i).copied().unwrap_or(u32::MAX) as usize;
        if let Some(l) = lines.get_mut(zi).filter(|l| l.op == "INIT_FCALL") {
            l.stack = None;
            l.op1 = Z::Num(o.op1);
        }
    }
}

/// One lowered and finished op array.
struct Done {
    lines: Vec<ZLine>,
    /// The original index of each CV left.
    kept: Vec<u32>,
    /// `op_array->T`.
    tmps: u32,
    live: Vec<passes::LiveRange>,
    num_args: u32,
    /// The exception table.
    exc: Vec<[Option<u32>; 4]>,
}

fn finish(idx: usize, e: &Entry, res: &lower_zend::Resolver<'_>) -> Done {
    let lower_zend::Lowered { mut lines, first_z } =
        lower_zend::lower_zend(&e.func, e.scope.clone(), &e.dyn_defs, res);
    passes::resolve_labels(&mut lines, &first_z);
    let ncv = cv_names_of(&e.func).len();
    let mut try_targets = Vec::new();
    let has_try = e.func.code.zend.get().is_some_and(|z| {
        for tc in &z.try_catch {
            for op in [tc.catch_op, tc.finally_op, tc.finally_end] {
                if op != 0 {
                    if let Some(&zi) = first_z.get(op as usize) {
                        try_targets.push(zi as usize);
                    }
                }
            }
        }
        !z.try_catch.is_empty()
    });
    // `zend_dfa_analyze_op_array` refuses an op array with a `try`: with
    // the call graph its `zend_func_info` is dropped, so
    // `zend_adjust_fcall_stack_size_graph` leaves its calls' frame sizes
    // as compiled.
    if has_try && uses_call_graph(res.level) {
        keep_compiled_frame_sizes(&mut lines, &first_z, e);
    }
    let has_finally = e
        .func
        .code
        .zend
        .get()
        .is_some_and(|z| z.try_catch.iter().any(|tc| tc.finally_op != 0));
    let zctx = zopt::ZOptCtx {
        func: &e.func,
        is_main: e.is_main,
        scope: e.scope.as_deref(),
        ncv,
        res,
        try_targets,
        has_try,
        has_finally,
    };
    zopt::optimize_zlines(&mut lines, &zctx);
    if res.level & (super::PASS_6 | super::PASS_8) != 0 {
        passes::drop_empty_foreach(&mut lines);
    }
    let shape = passes::FuncShape {
        is_main: e.is_main,
        ncv,
        params: e
            .func
            .params
            .iter()
            .map(|p| passes::decl_type(p.ty.as_ref()))
            .collect(),
        by_ref: e.func.params.iter().map(|p| p.by_ref).collect(),
        bound: e.func.uses.iter().map(|u| (u.cv, u.by_ref)).collect(),
        ret: e
            .func
            .return_type
            .as_deref()
            .filter(|_| e.func.flags & flags::RETURN_REF == 0)
            .map(passes::pure_type),
        ret_classes: passes::ret_classes(
            e.func.return_type.as_deref(),
            e.scope.as_deref(),
            &|lc| res.class_decl(lc).is_some(),
        ),
        scope: e.scope.clone(),
        overloading: res.level & passes::IGNORE_OVERLOADING == 0,
    };
    let level = res.level;
    apply_callee_returns(&mut lines, res);
    let types = passes::infer(&lines, &shape);
    if !has_try {
        record_return_info(idx, e, &lines, &types, res);
    }
    if level & super::PASS_6 != 0 && !e.is_main && passes::dfa_allowed(&lines) {
        passes::dfa(&mut lines, &types, &shape);
    }
    let (mut lines, new_idx) = passes::remove_nops(lines);
    // `try_catch_array`: try, catch, finally and finally-end oplines.
    let at = |l: u32| -> u32 {
        let z = first_z
            .get(l as usize)
            .or_else(|| first_z.last())
            .copied()
            .unwrap_or(0) as usize;
        new_idx
            .get(z)
            .or_else(|| new_idx.last())
            .copied()
            .unwrap_or(0)
    };
    let mut exc: Vec<[Option<u32>; 4]> = e
        .func
        .code
        .zend
        .get()
        .map(|z| {
            z.try_catch
                .iter()
                .map(|tc| {
                    let catch = (tc.catch_op != 0).then(|| at(tc.catch_op));
                    let (fin, fin_end) = if tc.finally_op != 0 {
                        let mut end = at(tc.finally_end);
                        if end > 0
                            && lines.get(end as usize).is_none_or(|l| l.op != "FAST_RET")
                            && lines
                                .get(end as usize - 1)
                                .is_some_and(|l| l.op == "FAST_RET")
                        {
                            end -= 1;
                        }
                        (Some(at(tc.finally_op)), Some(end))
                    } else {
                        (None, None)
                    };
                    [Some(at(tc.try_op)), catch, fin, fin_end]
                })
                .collect()
        })
        .unwrap_or_default();
    exc.sort_by_key(|e| e[0]);
    let kept = if level & super::PASS_13 != 0 {
        passes::compact_cvs(&mut lines, ncv)
    } else {
        (0..u32::try_from(ncv).unwrap_or(0)).collect()
    };
    let mut is_var: HashMap<u32, bool> = HashMap::new();
    for l in &lines {
        if let Some(t) = l.res.tmp() {
            is_var.insert(t, l.res_var);
        }
        // `FE_FETCH_RW` writes a VAR value operand.
        if l.op == "FE_FETCH_RW" {
            if let Some(t) = l.op2.tmp() {
                is_var.insert(t, true);
            }
        }
    }
    // Without the optimizer's type information every live range stays.
    let typed = level & super::PASS_6 != 0;
    let needs: Vec<bool> = lines
        .iter()
        .map(|l| {
            if !typed {
                return true;
            }
            l.res.tmp().is_none_or(|t| {
                types
                    .tmp
                    .get(&t)
                    .is_none_or(|ty| ty & passes::ty::REFCOUNTED != 0)
            })
        })
        .collect();
    for l in &mut lines {
        l.op1_var = l
            .op1
            .tmp()
            .is_some_and(|t| is_var.get(&t).copied().unwrap_or(false));
        l.op2_var = l
            .op2
            .tmp()
            .is_some_and(|t| is_var.get(&t).copied().unwrap_or(false));
    }
    let has_finally = e
        .func
        .code
        .zend
        .get()
        .is_some_and(|z| z.try_catch.iter().any(|tc| tc.finally_op != 0));
    let tmps = if level & super::PASS_9 != 0 {
        passes::compact_tmps(&mut lines, has_finally)
    } else {
        let compiled_t = e.func.code.zend.get().map_or(0, |z| z.t);
        passes::compiled_tmps(&mut lines, compiled_t)
    };
    let mut live =
        passes::live_ranges(&mut lines, tmps, &|i| needs.get(i).copied().unwrap_or(true));
    // Without pass 7 `zend_optimize` itself dumps "after optimizer" with
    // no `ZEND_DUMP_LIVE_RANGES` flag (`zend_optimizer.c`), so no ranges print.
    if level & super::PASS_7 == 0 {
        live.clear();
    }
    let num_args = u32::try_from(e.func.params.iter().filter(|p| !p.variadic).count()).unwrap_or(0);
    Done {
        lines,
        kept,
        tmps,
        live,
        num_args,
        exc,
    }
}

/// The op array as `zend_compile` left it, which `zend_optimize` dumps
/// "before optimizer": every opline with the temporaries `zend_compile`
/// numbered, and the live ranges and exception table of `pass_two`.
fn finish_raw(e: &Entry, res: &lower_zend::Resolver<'_>) -> Done {
    let lower_zend::Lowered { mut lines, first_z } =
        lower_zend::lower_zend(&e.func, e.scope.clone(), &e.dyn_defs, res);
    passes::resolve_labels(&mut lines, &first_z);
    let ncv = u32::try_from(cv_names_of(&e.func).len()).unwrap_or(0);
    let at = |l: u32| -> u32 {
        first_z
            .get(l as usize)
            .or_else(|| first_z.last())
            .copied()
            .unwrap_or(0)
    };
    let oa = e.func.code.zend.get();
    // `INIT_FCALL`'s `op1.num` is the frame size `zend_compile` gave it
    // (`zend_vm_calc_used_stack`), not the adjusted one.
    keep_compiled_frame_sizes(&mut lines, &first_z, e);
    // A temporary prints as its result does (`IS_VAR` or `IS_TMP_VAR`).
    let mut is_var: HashMap<u32, bool> = HashMap::new();
    for l in &lines {
        if let Some(t) = l.res.tmp() {
            is_var.insert(t, l.res_var);
        }
    }
    for l in &mut lines {
        if let Some(&v) = l.op1.tmp().and_then(|t| is_var.get(&t)) {
            l.op1_var = v;
        }
        if let Some(&v) = l.op2.tmp().and_then(|t| is_var.get(&t)) {
            l.op2_var = v;
        }
    }
    let live = oa.map_or_else(Vec::new, |oa| {
        oa.live_range
            .iter()
            .map(|r| passes::LiveRange {
                var: crate::zend_op::ex_var_to_num(r.var & !crate::zend_opcode::ZEND_LIVE_MASK)
                    .saturating_sub(oa.last_var),
                kind: match r.var & crate::zend_opcode::ZEND_LIVE_MASK {
                    crate::zend_opcode::ZEND_LIVE_LOOP => "loop",
                    crate::zend_opcode::ZEND_LIVE_SILENCE => "silence",
                    crate::zend_opcode::ZEND_LIVE_ROPE => "rope",
                    crate::zend_opcode::ZEND_LIVE_NEW => "new",
                    _ => "tmp/var",
                },
                start: at(r.start),
                end: at(r.end),
            })
            .collect()
    });
    let exc = oa.map_or_else(Vec::new, |oa| {
        oa.try_catch
            .iter()
            .map(|tc| {
                let opt = |op: u32| (op != 0).then(|| at(op));
                [
                    Some(at(tc.try_op)),
                    opt(tc.catch_op),
                    opt(tc.finally_op),
                    opt(tc.finally_end),
                ]
            })
            .collect()
    });
    let num_args = u32::try_from(e.func.params.iter().filter(|p| !p.variadic).count()).unwrap_or(0);
    Done {
        lines,
        kept: (0..ncv).collect(),
        tmps: oa.map_or(0, |oa| oa.t),
        live,
        num_args,
        exc,
    }
}

/// `%g` of C's printf.
fn fmt_g(f: f64) -> String {
    if f.is_nan() {
        return "nan".into();
    }
    if f.is_infinite() {
        return if f < 0.0 { "-inf".into() } else { "inf".into() };
    }
    if f == 0.0 {
        return if f.is_sign_negative() {
            "-0".into()
        } else {
            "0".into()
        };
    }
    let sci = format!("{f:.5e}");
    let (mant, exp) = sci.split_once('e').unwrap_or((sci.as_str(), "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let trim = |s: &str| -> String {
        if s.contains('.') {
            s.trim_end_matches('0').trim_end_matches('.').to_string()
        } else {
            s.to_string()
        }
    };
    if (-4..6).contains(&exp) {
        let decimals = usize::try_from(5 - exp).unwrap_or(0);
        trim(&format!("{f:.decimals$}"))
    } else {
        let sign = if exp < 0 { '-' } else { '+' };
        format!("{}e{sign}{:02}", trim(mant), exp.abs())
    }
}

/// `zend_dump_const` (without the leading space).
fn write_const(out: &mut Vec<u8>, v: &Value) {
    match v.kind() {
        Kind::Undef | Kind::Null => out.extend_from_slice(b"null"),
        Kind::Bool(false) => out.extend_from_slice(b"bool(false)"),
        Kind::Bool(true) => out.extend_from_slice(b"bool(true)"),
        Kind::Int(i) => out.extend_from_slice(format!("int({i})").as_bytes()),
        Kind::Float(f) => out.extend_from_slice(format!("float({})", fmt_g(*f)).as_bytes()),
        Kind::Str(s) => {
            out.extend_from_slice(b"string(\"");
            for &c in s.as_bytes() {
                match c {
                    b'\n' => out.extend_from_slice(b"\\n"),
                    b'\r' => out.extend_from_slice(b"\\r"),
                    b'\t' => out.extend_from_slice(b"\\t"),
                    0x0c => out.extend_from_slice(b"\\f"),
                    0x0b => out.extend_from_slice(b"\\v"),
                    b'\\' => out.extend_from_slice(b"\\\\"),
                    0x1b => out.extend_from_slice(b"\\e"),
                    b'"' => out.extend_from_slice(b"\\\""),
                    c if !(32..=126).contains(&c) => {
                        out.extend_from_slice(format!("\\x{c:02X}").as_bytes());
                    }
                    c => out.push(c),
                }
            }
            out.extend_from_slice(b"\")");
        }
        Kind::Array(_) => out.extend_from_slice(b"array(...)"),
        Kind::Object(_) => out.extend_from_slice(b"zval(type=8)"),
        Kind::Resource(_) => out.extend_from_slice(b"zval(type=9)"),
        Kind::Reference(_) => out.extend_from_slice(b"zval(type=10)"),
    }
}

/// Prints one operand with its leading space.
fn write_z(out: &mut Vec<u8>, z: &Z, is_var: bool, d: &Done, names: &[php_runtime::ZStr]) {
    let last_var = u32::try_from(d.kept.len()).unwrap_or(0);
    match z {
        Z::Unused => {}
        Z::Cv(c) => {
            out.push(b' ');
            write_cv(out, *c, d, names);
        }
        Z::Tmp(t) => {
            let k = if is_var { 'V' } else { 'T' };
            out.extend_from_slice(format!(" {k}{}", last_var + t).as_bytes());
        }
        Z::Const(v) => {
            out.push(b' ');
            write_const(out, v);
        }
        Z::Num(n) => out.extend_from_slice(format!(" {n}").as_bytes()),
        Z::Label(l) | Z::ZLabel(l) => out.extend_from_slice(format!(" {l:04}").as_bytes()),
        Z::Text(t) => {
            if !t.is_empty() {
                out.push(b' ');
                out.extend_from_slice(t.as_bytes());
            }
        }
    }
}

/// The jump table of `MATCH` as `zend_dump_op` prints it: ` "key": NNNN,`
/// (string keys raw, unescaped) or ` key: NNNN,` per entry, then
/// ` default:` (the default target follows as the extended jump).
fn write_jump_table(out: &mut Vec<u8>, jt: &[(Value, Z)]) {
    for (k, z) in jt {
        match k.kind() {
            Kind::Str(s) => {
                out.extend_from_slice(b" \"");
                out.extend_from_slice(s.as_bytes());
                out.extend_from_slice(b"\":");
            }
            Kind::Int(i) => out.extend_from_slice(format!(" {i}:").as_bytes()),
            _ => {}
        }
        if let Z::Label(l) | Z::ZLabel(l) = z {
            out.extend_from_slice(format!(" {l:04},").as_bytes());
        }
    }
    out.extend_from_slice(b" default:");
}

fn write_cv(out: &mut Vec<u8>, c: u32, d: &Done, names: &[php_runtime::ZStr]) {
    let name = d
        .kept
        .get(c as usize)
        .and_then(|&o| names.get(o as usize))
        .map(|n| n.as_bytes().to_vec())
        .unwrap_or_default();
    out.extend_from_slice(format!("CV{c}($").as_bytes());
    out.extend_from_slice(&name);
    out.push(b')');
}

/// `zend_get_opcode_flags` of the opcode `name` (without its `ZEND_`).
fn opcode_flags(name: &str) -> u32 {
    crate::zend_op::OPCODE_NAMES
        .iter()
        .position(|n| n.and_then(|n| n.strip_prefix("ZEND_")) == Some(name))
        .and_then(|i| crate::zend_op::OPCODE_FLAGS.get(i).copied())
        .unwrap_or(0)
}

/// What `zend_dump_unused_op` prints for an unused operand whatever number
/// it holds, given the operand's `ZEND_VM_OP_*` flags.
fn write_unused(out: &mut Vec<u8>, op_flags: u32) {
    use crate::zend_op::{
        ZEND_VM_OP_CONSTRUCTOR, ZEND_VM_OP_MASK, ZEND_VM_OP_NEXT, ZEND_VM_OP_THIS,
    };
    match op_flags & ZEND_VM_OP_MASK {
        ZEND_VM_OP_THIS => out.extend_from_slice(b" THIS"),
        ZEND_VM_OP_NEXT => out.extend_from_slice(b" NEXT"),
        ZEND_VM_OP_CONSTRUCTOR => out.extend_from_slice(b" CONSTRUCTOR"),
        _ => {}
    }
}

/// `zend_dump_op`'s text of a `ZEND_VM_EXT_TYPE_MASK` `extended_value`
/// (`TYPE_CHECK`'s `MAY_BE_*` mask).
fn write_type_mask(out: &mut Vec<u8>, mask: u32) {
    use passes::ty;
    let text: &[u8] = match mask {
        ty::NULL => b" (null)",
        ty::FALSE => b" (false)",
        ty::TRUE => b" (true)",
        ty::LONG => b" (long)",
        ty::DOUBLE => b" (double)",
        ty::STRING => b" (string)",
        ty::ARRAY => b" (array)",
        ty::OBJECT => b" (object)",
        ty::RESOURCE => b" (resource)",
        ty::BOOL => b" (bool)",
        _ => {
            out.extend_from_slice(b" TYPE");
            ssa::write_type(out, mask, None);
            return;
        }
    };
    out.extend_from_slice(text);
}

/// `zend_vm_calc_used_stack` after `zend_adjust_fcall_stack_size`.
fn stack_size(s: StackOf, done: &[Done]) -> u32 {
    const FRAME_SLOTS: u32 = 5;
    match s {
        StackOf::Internal(n) => (FRAME_SLOTS + n) * 16,
        StackOf::User(i, n) => done.get(i).map_or((FRAME_SLOTS + n) * 16, |d| {
            let vars = u32::try_from(d.kept.len()).unwrap_or(0);
            (FRAME_SLOTS + n + d.tmps + vars - d.num_args.min(n).min(vars)) * 16
        }),
    }
}

/// `zend_vm_calc_used_stack` as the compiler stored it: a user callee's
/// compiled CV and temporary counts (`last_var`, `T`). Until
/// `zend_adjust_fcall_stack_size_graph` runs after the DFA pass, that is
/// the size every `INIT_FCALL` holds.
pub(super) fn compiled_stack_size(s: StackOf, funcs: &[Fun]) -> u32 {
    const FRAME_SLOTS: u32 = 5;
    match s {
        StackOf::Internal(n) => (FRAME_SLOTS + n) * 16,
        StackOf::User(i, n) => funcs.get(i).map_or((FRAME_SLOTS + n) * 16, |f| {
            let vars = u32::try_from(cv_names_of(f).len()).unwrap_or(0);
            let tmps = f.code.zend.get().map_or(0, |oa| oa.t);
            let num_args =
                u32::try_from(f.params.iter().filter(|p| !p.variadic).count()).unwrap_or(0);
            (FRAME_SLOTS + n + tmps + vars - num_args.min(n).min(vars)) * 16
        }),
    }
}

/// How [`write_entry`] prints an op array.
#[derive(Clone, Copy)]
struct Style<'a> {
    /// The pass the dump precedes or follows (`"after optimizer"`).
    msg: &'a str,
    /// `ZEND_DUMP_LINE_NUMBERS`: each opline starts with its line.
    line_numbers: bool,
    /// The op array has a `zend_func_info`, the call graph's, with nothing
    /// inferred yet: `zend_dump_op_array` prints its return type and
    /// range.
    return_info: bool,
}

/// `; return` of a `zend_func_info` nothing was inferred for
/// (`zend_dump_type_info` of no type, `zend_dump_range` of a zeroed range).
const NO_RETURN_INFO: &[u8] = b"     ; return  [] RANGE[0..0]\n";

fn write_entry(
    out: &mut Vec<u8>,
    e: &Entry,
    d: &Done,
    done: &[Done],
    style: Style<'_>,
    line_end: u32,
) {
    let msg = style.msg;
    let names = cv_names_of(&e.func);
    out.push(b'\n');
    out.extend_from_slice(&e.name);
    out.extend_from_slice(
        format!(
            ":\n     ; (lines={}, args={}, vars={}, tmps={})\n",
            d.lines.len(),
            d.num_args,
            d.kept.len(),
            d.tmps
        )
        .as_bytes(),
    );
    out.extend_from_slice(format!("     ; ({msg})\n     ; ").as_bytes());
    out.extend_from_slice(e.func.code.filename.as_bytes());
    let (start, end) = if e.is_main {
        (1, line_end)
    } else {
        (e.func.line_start, e.func.line_end)
    };
    out.extend_from_slice(format!(":{start}-{end}\n").as_bytes());
    if style.return_info {
        out.extend_from_slice(NO_RETURN_INFO);
    }
    let last_var = u32::try_from(d.kept.len()).unwrap_or(0);
    for (i, l) in d.lines.iter().enumerate() {
        if style.line_numbers {
            out.extend_from_slice(format!("L{:04} ", l.lineno).as_bytes());
        }
        out.extend_from_slice(format!("{i:04} ").as_bytes());
        match &l.res {
            Z::Cv(c) => {
                write_cv(out, *c, d, names);
                out.extend_from_slice(b" = ");
            }
            Z::Tmp(t) => {
                let k = if l.res_var { 'V' } else { 'T' };
                out.extend_from_slice(format!("{k}{} = ", last_var + t).as_bytes());
            }
            _ => {}
        }
        let vm_flags = opcode_flags(l.op);
        out.extend_from_slice(l.op.as_bytes());
        out.extend_from_slice(l.suffix.as_bytes());
        if l.op == "TYPE_CHECK" {
            write_type_mask(out, zopt::parse_type_mask(&l.ext));
        } else {
            out.extend_from_slice(l.ext.as_bytes());
        }
        let op1 = match l.stack {
            Some(s) => Z::Num(stack_size(s, done)),
            None => l.op1.clone(),
        };
        if matches!(op1, Z::Unused) {
            write_unused(out, crate::zend_op::zend_vm_op1_flags(vm_flags));
        } else {
            write_z(out, &op1, l.op1_var, d, names);
        }
        if let Some(jt) = &l.jt {
            write_jump_table(out, jt);
        }
        if matches!(l.op2, Z::Unused) && l.jt.is_none() {
            write_unused(out, crate::zend_op::zend_vm_op2_flags(vm_flags));
        } else {
            write_z(out, &l.op2, l.op2_var, d, names);
        }
        if let Some(j) = &l.ext_jmp {
            write_z(out, j, false, d, names);
        }
        out.push(b'\n');
    }
    if !d.live.is_empty() {
        out.extend_from_slice(b"LIVE RANGES:\n");
        for r in &d.live {
            out.extend_from_slice(
                format!(
                    "     {}: {:04} - {:04} ({})\n",
                    last_var + r.var,
                    r.start,
                    r.end,
                    r.kind
                )
                .as_bytes(),
            );
        }
    }
    if !d.exc.is_empty() {
        out.extend_from_slice(b"EXCEPTION TABLE:\n");
        for e in &d.exc {
            let f = |x: Option<u32>| x.map_or_else(|| "-".to_string(), |v| format!("{v:04}"));
            out.extend_from_slice(
                format!("     {}, {}, {}, {}\n", f(e[0]), f(e[1]), f(e[2]), f(e[3])).as_bytes(),
            );
        }
    }
}

/// What the dump knows of an internal function: its flags and return type.
pub type InternalInfo<'a> = dyn Fn(&[u8]) -> (u32, Option<crate::types::TypeDecl>) + 'a;

/// The dumps of one op array.
#[derive(Debug, Default)]
pub struct EntryDump {
    /// `zend_optimize`'s "before optimizer" dump (empty unless
    /// `ZEND_DUMP_BEFORE_OPTIMIZER` asks for it).
    pub before: Vec<u8>,
    /// The "after optimizer" dump (empty unless
    /// `ZEND_DUMP_AFTER_OPTIMIZER` asks for it).
    pub after: Vec<u8>,
}

/// The dumps of a script's op arrays, in `zend_foreach_op_array` order.
#[derive(Debug, Default)]
pub struct UnitDumps {
    /// The main code's.
    pub main: EntryDump,
    /// Those of its functions, methods and property hooks.
    pub rest: Vec<EntryDump>,
}

impl UnitDumps {
    /// The dumps in the order `zend_optimize_script` prints them, `dfa`
    /// being the DFA pass's own. With pass 7 `zend_optimize` dumps every op
    /// array "before optimizer", and when all are optimized
    /// `step_dump_after_optimizer` dumps each one again; without it
    /// `zend_optimize` dumps one op array before and after, then the next.
    #[must_use]
    pub fn join(&self, dfa: &[u8], level: u32) -> Vec<u8> {
        let all = || std::iter::once(&self.main).chain(&self.rest);
        let mut out = Vec::new();
        if level & super::PASS_7 == 0 {
            for d in all() {
                out.extend_from_slice(&d.before);
                out.extend_from_slice(&d.after);
            }
            out.extend_from_slice(dfa);
        } else {
            for d in all() {
                out.extend_from_slice(&d.before);
            }
            out.extend_from_slice(dfa);
            for d in all() {
                out.extend_from_slice(&d.after);
            }
        }
        out
    }
}

/// Whether `zend_optimize_script` optimizes with the call graph, which
/// gives every op array a `zend_func_info` before `zend_optimize` runs.
/// `zend_get_func_info`: a call to an op array the call graph analysed
/// before this one returns what that one's inference gave
/// (`func_info->return_info`), not just what it declares.
fn apply_callee_returns(lines: &mut [ZLine], res: &lower_zend::Resolver<'_>) {
    if !uses_call_graph(res.level) {
        return;
    }
    let inferred = res.inferred_ret.borrow();
    for l in lines {
        if let Some(&t) = l.callee.and_then(|u| inferred.get(&u)) {
            l.ret = Some(t);
        }
    }
}

/// The `return_info` of entry `idx` (`zend_func_return_info`), for the
/// calls of the op arrays after it, unless `zend_dfa_analyze_op_array`
/// refuses it: variables accessed by name (a `try` the caller checks).
fn record_return_info(
    idx: usize,
    e: &Entry,
    lines: &[ZLine],
    types: &passes::Types,
    res: &lower_zend::Resolver<'_>,
) {
    if !uses_call_graph(res.level) || e.is_main || passes::indirect_var_access(lines) {
        return;
    }
    let t = if e.func.is_generator() {
        passes::ty::OBJECT
    } else {
        passes::return_type(lines, types, e.func.return_type.as_deref())
    };
    if t != 0 {
        res.inferred_ret.borrow_mut().insert(idx, t);
    }
}

const fn uses_call_graph(level: u32) -> bool {
    level & (super::PASS_6 | super::PASS_7) == (super::PASS_6 | super::PASS_7)
}

/// Dumps every op array of `unit` as `zend_dump_op_array` does for the
/// `ZEND_DUMP_BEFORE_OPTIMIZER` and `ZEND_DUMP_AFTER_OPTIMIZER` bits of
/// `debug` (`opcache.opt_debug_level`). `functions` is the function table
/// the unit was compiled against and `internal` gives the [`flags`] and
/// return type of its internal functions; `level` is
/// `opcache.optimization_level`; `main_line_end` the last line of the
/// file (`op_array->line_end` of the main code).
#[must_use]
pub fn dump_unit_entries(
    unit: &CompiledUnit,
    functions: &dyn FunctionTable,
    internal: &InternalInfo<'_>,
    level: u32,
    main_line_end: u32,
    debug: i64,
) -> UnitDumps {
    let entries = collect(unit);
    let res = ssa::resolver(unit, &entries, functions, internal, level);
    let mut dumps: Vec<EntryDump> = entries.iter().map(|_| EntryDump::default()).collect();
    if debug & DUMP_BEFORE_OPTIMIZER != 0 {
        let done: Vec<Done> = entries.iter().map(|e| finish_raw(e, &res)).collect();
        let style = Style {
            msg: "before optimizer",
            line_numbers: debug & DUMP_LINE_NUMBERS_PASSTHRU != 0,
            return_info: uses_call_graph(level),
        };
        for ((e, d), out) in entries.iter().zip(&done).zip(&mut dumps) {
            write_entry(&mut out.before, e, d, &done, style, main_line_end);
        }
    }
    if debug & DUMP_AFTER_OPTIMIZER != 0 {
        let done: Vec<Done> = entries
            .iter()
            .enumerate()
            .map(|(i, e)| finish(i, e, &res))
            .collect();
        let style = Style {
            msg: "after optimizer",
            line_numbers: false,
            return_info: false,
        };
        for ((e, d), out) in entries.iter().zip(&done).zip(&mut dumps) {
            write_entry(&mut out.after, e, d, &done, style, main_line_end);
        }
    }
    let mut dumps = dumps.into_iter();
    UnitDumps {
        main: dumps.next().unwrap_or_default(),
        rest: dumps.collect(),
    }
}

/// The "after optimizer" dump of every op array of `unit` (the arguments
/// are those of [`dump_unit_entries`]).
#[must_use]
pub fn dump_unit(
    unit: &CompiledUnit,
    functions: &dyn FunctionTable,
    internal: &InternalInfo<'_>,
    level: u32,
    main_line_end: u32,
) -> Vec<u8> {
    let dumps = dump_unit_entries(
        unit,
        functions,
        internal,
        level,
        main_line_end,
        DUMP_AFTER_OPTIMIZER,
    );
    let mut out = dumps.main.after;
    for d in dumps.rest {
        out.extend(d.after);
    }
    out
}

thread_local! {
    /// The dumps of the files compiled while preloading
    /// ([`keep_preload_dump`]).
    static PRELOAD_DUMPS: std::cell::RefCell<Vec<UnitDumps>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Keeps the dumps of a file compiled while preloading for
/// [`flush_preload_dumps`].
pub fn keep_preload_dump(dumps: UnitDumps) {
    PRELOAD_DUMPS.with(|d| d.borrow_mut().push(dumps));
}

/// The dumps [`keep_preload_dump`] kept, in the order `preload_optimize()`
/// optimizes the scripts: the `$PRELOAD$` script (an empty main and the
/// preloaded functions and methods), then each preloaded file, of which
/// only the main code is left. `level` and `debug` are
/// `opcache.optimization_level` and `opcache.opt_debug_level`. Empty when
/// no dump was kept.
#[must_use]
pub fn flush_preload_dumps(level: u32, debug: i64) -> Vec<u8> {
    let kept = PRELOAD_DUMPS.with(|d| std::mem::take(&mut *d.borrow_mut()));
    if kept.is_empty() || debug & (DUMP_BEFORE_OPTIMIZER | DUMP_AFTER_OPTIMIZER) == 0 {
        return Vec::new();
    }
    // `accel_preload()` builds the `$PRELOAD$` main code itself: one
    // zeroed `RETURN null`.
    let empty_main = |msg: &str, return_info: bool, line_numbers: bool| -> Vec<u8> {
        let mut s = format!(
            "\n$_main:\n     ; (lines=1, args=0, vars=0, tmps=0)\n     ; ({msg})\n     ; $PRELOAD$:0-0\n"
        )
        .into_bytes();
        if return_info {
            s.extend_from_slice(NO_RETURN_INFO);
        }
        if line_numbers {
            s.extend_from_slice(b"L0000 ");
        }
        s.extend_from_slice(b"0000 RETURN null\n");
        s
    };
    let mut script = UnitDumps::default();
    if debug & DUMP_BEFORE_OPTIMIZER != 0 {
        script.main.before = empty_main(
            "before optimizer",
            uses_call_graph(level),
            debug & DUMP_LINE_NUMBERS_PASSTHRU != 0,
        );
    }
    if debug & DUMP_AFTER_OPTIMIZER != 0 {
        script.main.after = empty_main("after optimizer", false, false);
    }
    let mut mains = Vec::with_capacity(kept.len());
    for unit in kept {
        script.rest.extend(unit.rest);
        mains.push(unit.main);
    }
    let mut out = script.join(&[], level);
    for main in mains {
        let file = UnitDumps {
            main,
            rest: Vec::new(),
        };
        out.extend(file.join(&[], level));
    }
    out
}

/// `op_array->line_end` of a file's main code: the lexer's line at the end
/// of `src` (up to `__halt_compiler();` when there is one).
#[must_use]
pub fn main_line_end(src: &[u8], halt_offset: Option<usize>) -> u32 {
    let src = halt_offset.map_or(src, |o| &src[..o.min(src.len())]);
    let n = src.iter().filter(|&&c| c == b'\n').count();
    u32::try_from(n + 1).unwrap_or(u32::MAX)
}
