// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! The single-compile declaration builder (issue #61).
//!
//! The C-ops compile pass walks the file once and records every declaration
//! it compiles ([`DeclRecorder`]). This module derives the declaration
//! artifacts the old declarations compiler used to produce — the unit's
//! [`DeclTable`], the `Fun` hosts, the `Rc<ClassDecl>`s and the
//! hoisted lists — from those records, the AST and the per-declaration C-ops
//! artifacts, so `compile_with_functions` (the old compiler's second AST
//! walk) comes off the cold path.
//!
//! The contracts the records already fix (stage 1-2, `decl_oracle_tests`):
//!
//! * Record order **is** the unit table's order: nested declarations are
//!   recorded before the declaration that encloses them (`merge_child`), and
//!   the emitted `ZEND_DECLARE_*` operands index the unit table at exactly
//!   those positions (stage 2 verified the order against the old unit's
//!   tables on six oracle fixtures).
//! * A host's `code.decls` is its **own** table — the declarations nested in
//!   its body, sharing the unit table's `Rc`s — because `localize_decls`
//!   (`zend_execute.rs`) position-matches each op's declaration by
//!   `Rc::ptr_eq` against it. The main file's own table is the unit table
//!   itself.
//! * A closure's host name is `record.lc`: the synthesized `{closure:...}`
//!   name verbatim (exact case — it feeds runtime errors and reflection),
//!   while a named function's is `record.name` (declared case,
//!   namespace-prefixed).
use std::cell::Cell;
use std::collections::VecDeque;
use std::rc::Rc;

use php_parser::visit::{self, Visitor};

use crate::ast;
use crate::class::{AttributeInfo, ClassDecl, ClassKind, PropDecl};
use crate::compiler::attrs::target;
use crate::compiler::decl::is_superglobal_or_globals;
use crate::compiler::{
    ActiveFn, CResult, ClassCtx, CompileError, CompileOptions, CompiledUnit, DeclMeta, FnKind,
    FxMap, UnitMeta,
};
use crate::func::{self, flags, ClosureUse, Fun, UserFunction};
use crate::opcode::{Code, DeclTable, OpArray, ParamInfo, StaticVarDecl};
use crate::types::mask;
use crate::zend_compile::{concat_names, DeclRecorder, FnRecord};
use php_runtime::{Value, ZStr};

/// One function-shaped record's built artifacts: the host the unit table
/// carries, and the host's own declaration table.
pub(crate) struct BuiltFn {
    /// The `Fun` placed in the unit table at this record's
    /// position. Its `code` is a synthesized empty op array (the C-ops body
    /// is attached later, `attach_unit_op_arrays`/`attach_closure_body`);
    /// its `code.decls` is [`Self::own`].
    pub host: Fun,
    /// The host's own table: the declarations nested in this host's body, in
    /// the order its body compiled them (children before parent, siblings in
    /// source order — the record order restricted to this body). Shares the
    /// unit table's `Rc`s, so `localize_decls` finds each one by
    /// `Rc::ptr_eq`. An empty table for a body with no nested declarations.
    pub own: crate::func::Handle<DeclTable>,
}

/// Everything the builder derives from one file's [`DeclRecorder`]: the
/// `CompiledUnit`'s declaration side, in a `declare_hoisted`-compatible
/// envelope.
pub(crate) struct BuiltDecls {
    /// The unit's declaration table: every record in record order. Also the
    /// main op array's own table (`Rc::ptr_eq` — the old compiler's main
    /// context declared into the unit table itself).
    pub table: crate::func::Handle<DeclTable>,
    /// `CompiledUnit::hoisted_functions`: unit-table indices of the
    /// top-level, unconditional function declarations, in table order.
    pub hoisted_functions: Vec<u32>,
    /// `CompiledUnit::hoisted_classes`: unit-table indices of the top-level
    /// early-bindable class declarations, in table order.
    pub hoisted_classes: Vec<u32>,
    /// Per [`DeclRecorder::functions`] record, in order: the built host and
    /// its own table.
    pub functions: Vec<BuiltFn>,
    /// Per [`DeclRecorder::classes`] record, in order: the built
    /// `ClassDecl` (the same `Rc`s the unit table carries — pointer identity
    /// is the inheritance cache's key).
    pub classes: Vec<Rc<ClassDecl>>,
    /// Compile-time warnings (parser diagnostics + declaration/use warnings)
    /// to surface via `CompiledUnit::warnings`.
    pub warnings: Vec<(i64, String, u32)>,
    /// Number of top-level `static` variables in the main script (used by
    /// `include::reuse` to avoid reusing scripts with top-level statics).
    pub main_num_statics: u32,
}

/// The name a record's host carries: a named function's declared name
/// (case and namespace prefix kept), or — for a closure, whose `name` is
/// empty — its `lc`, the synthesized `{closure:...}` name verbatim.
pub(crate) fn host_name(record: &FnRecord) -> &[u8] {
    if record.name.is_empty() {
        &record.lc
    } else {
        &record.name
    }
}

/// The unit-table indices of the hoisted function declarations: the records
/// that are not nested, in table order. (`declare_hoisted` declares them
/// before the main code runs, C's early binding of top-level functions.)
pub(crate) fn hoisted_function_indices(recorder: &DeclRecorder) -> Vec<u32> {
    recorder
        .functions
        .iter()
        .enumerate()
        .filter(|(_, record)| !record.nested)
        .map(|(i, _)| u32::try_from(i).unwrap_or(u32::MAX))
        .collect()
}

/// Builds the unit's [`DeclTable`] from the records and the built
/// declarations.
///
/// Functions are placed in record order, asserting each record's `idx` (the
/// operand its emitted `ZEND_DECLARE_*` op carries) is its position — the
/// self-consistency the merge replaces the old-table matching with. Classes
/// carry no index (the old compiler assigned them positionally too) and are
/// placed in record order. The start maps are the records' `(start, index)`
/// pairs widened to the table's `(u32, u32)`.
pub(crate) fn place_table(
    recorder: &DeclRecorder,
    functions: &[Fun],
    classes: &[Rc<ClassDecl>],
    const_attributes: &[Rc<Vec<AttributeInfo>>],
) -> crate::func::Handle<DeclTable> {
    assert_eq!(
        functions.len(),
        recorder.functions.len(),
        "one host per function record"
    );
    assert_eq!(
        classes.len(),
        recorder.classes.len(),
        "one ClassDecl per class record"
    );
    for (at, record) in recorder.functions.iter().enumerate() {
        if let Some(idx) = record.idx {
            assert_eq!(
                idx as usize,
                at,
                "record {} ({}): emitted index {} is not its unit-table position {}",
                at,
                php_runtime::message::text(&record.lc),
                idx,
                at
            );
        }
    }
    let starts = |of: &[(u32, usize)]| -> Vec<(u32, u32)> {
        of.iter()
            .map(|&(start, i)| (start, u32::try_from(i).unwrap_or(u32::MAX)))
            .collect()
    };
    let table = DeclTable::default();
    table.functions.fill(functions.to_vec());
    table.classes.fill(classes.to_vec());
    table.const_attributes.fill(const_attributes.to_vec());
    table.closure_starts.fill(starts(&recorder.closure_starts));
    table
        .anon_class_starts
        .fill(starts(&recorder.anon_class_starts));
    crate::func::Handle::new(table)
}

/// Whether a built class declaration may be early bound
/// (`zend_do_early_binding`'s rule, replicated from
/// `compiler/decl.rs::can_early_bind`): an enum never is; a trait always is;
/// otherwise a class with no interfaces, no traits and no `__tostring`
/// method (whose `toString` conversion would need the parent bound first).
pub(crate) fn can_early_bind(decl: &ClassDecl) -> bool {
    if decl.kind == crate::class::ClassKind::Enum {
        return false;
    }
    if !decl.interfaces.is_empty() || !decl.traits.is_empty() {
        return false;
    }
    decl.kind == crate::class::ClassKind::Trait
        || !decl
            .methods
            .iter()
            .any(|m| m.name.as_bytes().eq_ignore_ascii_case(b"__tostring"))
}

/// The unit-table indices of the hoisted class declarations: the class
/// records that are not nested and whose built declaration may be early
/// bound, in table order (`ClassRecord::nested`'s documented rule: only a
/// top-level class can be hoisted and early bound).
pub(crate) fn hoisted_class_indices(
    recorder: &DeclRecorder,
    classes: &[Rc<ClassDecl>],
) -> Vec<u32> {
    recorder
        .classes
        .iter()
        .zip(classes)
        .enumerate()
        .filter(|(_, (record, decl))| !record.nested && can_early_bind(decl))
        .map(|(i, _)| u32::try_from(i).unwrap_or(u32::MAX))
        .collect()
}

/// The AST node a function-shaped record was compiled from. The join key is
/// the record's `start` (the declaration's first source byte) against the
/// node's first byte — confirmed at all three record sites in
/// `zend_compile.rs` (top-level and nested functions, closures and arrow
/// functions through `compile_lambda`). Methods are not records: their hosts
/// hang off [`ClassDecl::methods`].
pub(crate) enum FnAst<'a> {
    /// A top-level or nested `function` statement.
    Func(&'a ast::FunctionDecl),
    /// A `function (...) {...}` expression (possibly `static`).
    Closure(&'a ast::Closure),
    /// An `fn (...) => expr` (possibly `static`).
    Arrow(&'a ast::ArrowFn),
}

impl<'a> FnAst<'a> {
    pub(crate) fn params(&self) -> &'a [ast::Param] {
        match self {
            FnAst::Func(f) => &f.params,
            FnAst::Closure(c) => &c.params,
            FnAst::Arrow(a) => &a.params,
        }
    }

    pub(crate) fn by_ref(&self) -> bool {
        match self {
            FnAst::Func(f) => f.by_ref,
            FnAst::Closure(c) => c.by_ref,
            FnAst::Arrow(a) => a.by_ref,
        }
    }

    pub(crate) fn return_type(&self) -> Option<&'a ast::Type> {
        match self {
            FnAst::Func(f) => f.return_type.as_ref(),
            FnAst::Closure(c) => c.return_type.as_ref(),
            FnAst::Arrow(a) => a.return_type.as_ref(),
        }
    }

    pub(crate) fn is_generator(&self) -> bool {
        match self {
            FnAst::Func(f) => f.is_generator,
            FnAst::Closure(c) => c.is_generator,
            FnAst::Arrow(a) => a.is_generator,
        }
    }

    /// `static` closures and arrow functions. A `FunctionDecl` has no
    /// `is_static`: only expressions can be `static`.
    pub(crate) fn is_static(&self) -> bool {
        match self {
            FnAst::Func(_) => false,
            FnAst::Closure(c) => c.is_static,
            FnAst::Arrow(a) => a.is_static,
        }
    }

    pub(crate) fn attributes(&self) -> &'a ast::Attributes {
        match self {
            FnAst::Func(f) => &f.attributes,
            FnAst::Closure(c) => &c.attributes,
            FnAst::Arrow(a) => &a.attributes,
        }
    }

    pub(crate) fn doc_comment(&self) -> Option<&'a [u8]> {
        match self {
            FnAst::Func(f) => f.doc_comment.as_deref(),
            FnAst::Closure(c) => c.doc_comment.as_deref(),
            FnAst::Arrow(a) => a.doc_comment.as_deref(),
        }
    }

    /// The declaration's first line (the `function`/`fn`/`static` keyword's).
    pub(crate) fn line_start(&self) -> u32 {
        match self {
            FnAst::Func(f) => f.span.line,
            FnAst::Closure(c) => c.span.line,
            FnAst::Arrow(a) => a.span.line,
        }
    }

    /// The line of the declaration's closing brace.
    pub(crate) fn line_end(&self) -> u32 {
        match self {
            FnAst::Func(f) => f.end_line,
            FnAst::Closure(c) => c.end_line,
            FnAst::Arrow(a) => a.end_line,
        }
    }
}

/// Builds one function record's [`UserFunction`] host: the metadata the old
/// declarations compiler's `compile_body` derived from the AST (attributes,
/// parameters, uses, return type, flags, doc comment, lines), over a
/// synthesized empty op array whose `decls` is the host's own table (the
/// declarations nested in its body — the C-ops pass attaches the body later,
/// `attach_unit_op_arrays`/`attach_closure_body`, and sets the code's zend
/// side without touching `code.data`).
///
/// `compiler` is the record's throwaway replay compiler (its namespace and
/// uses decide attribute-argument name resolution and constant folding);
/// `class_name` is the enclosing class's name for a declaration inside a
/// method (closures and arrow functions in method bodies keep it, as the old
/// compiler's `current_class()` did).
///
/// Compile *errors* are replicated (the C-ops pass compiles the same body and
/// would report them anyway — the builder only ever sees records the pass
/// accepted, so these asserts document the invariant); the 8192 deprecation
/// *warnings* are not: stage 4-5 replicates them at the C-ops pass's own
/// sites, and a second copy here would double-report.
#[allow(clippy::too_many_lines)]
pub(crate) fn build_fn_host(
    record: &FnRecord,
    node: &FnAst<'_>,
    own: crate::func::Handle<DeclTable>,
    class_name: Option<&ZStr>,
    compiler: &mut DeclMeta,
) -> CResult<Fun> {
    let is_closure = !matches!(node, FnAst::Func(_));
    if is_closure {
        compiler.closure_depth += 1;
    }
    let result = build_fn_host_inner(record, node, own, class_name, compiler);
    if is_closure {
        compiler.closure_depth -= 1;
    }
    result
}

#[allow(clippy::too_many_lines)]
fn build_fn_host_inner(
    record: &FnRecord,
    node: &FnAst<'_>,
    own: crate::func::Handle<DeclTable>,
    class_name: Option<&ZStr>,
    compiler: &mut DeclMeta,
) -> CResult<Fun> {
    let line_start = node.line_start();
    // `zend_begin_func_decl` identifier deprecation + forbidden `assert`.
    if let FnAst::Func(fd) = node {
        let unq = &fd.name.name;
        if unq.eq_ignore_ascii_case(b"readonly")
            || unq.eq_ignore_ascii_case(b"let")
            || unq.eq_ignore_ascii_case(b"is")
        {
            compiler.warnings.push((
                8192,
                format!(
                    "Calling a function \"{}\" is deprecated since 8.6",
                    php_runtime::message::text(unq)
                ),
                fd.span.line,
            ));
        }
        if unq.eq_ignore_ascii_case(b"assert") {
            return compiler.err(
                "Defining a custom assert() function is not allowed, as the function has special semantics",
                fd.span.line,
            );
        }
    }
    let display_name = php_runtime::message::text(host_name(record)).into_owned();
    // Attributes first (`zend_compile_func_decl`). The owner names closures
    // in the attributes' arguments only, and a record is never a method
    // (whose owner is `Class::m()`): a named function's owner is its own
    // declared name.
    let owner = match node {
        FnAst::Func(_) if !node.attributes().is_empty() => {
            Some(format!("{}()", php_runtime::message::text(&record.name)))
        }
        _ => None,
    };
    // `CG(zend_lineno)` when `zend_compile_func_decl` compiles them: the
    // declaration's first line, or the line of a closure's last `use`
    // variable (`zend_compile_closure_binding`, which runs before).
    let attr_line = match node {
        FnAst::Closure(c) => c.uses.last().map_or(line_start, |u| u.name.span.line),
        _ => line_start,
    };
    let saved_owner = std::mem::replace(&mut compiler.attr_owner, owner);
    let attributes = compiler.attributes_at(node.attributes(), Some(attr_line));
    compiler.attr_owner = saved_owner;
    let attributes = attributes?;
    compiler.validate_attributes(&attributes, target::FUNCTION, 0, None, false, attr_line)?;
    let has = |n: &[u8]| attributes.iter().any(|a| a.name.eq_ignore_ascii_case(n));
    // `#[\NoDiscard]` on a void/never declaration (the method/closure wording
    // follows the old compiler's `current_class()` check).
    if has(b"NoDiscard") {
        if let Some(rt) = node.return_type() {
            if let ast::TypeKind::Named(n) = &rt.kind {
                let what = if class_name.is_some() {
                    "method"
                } else {
                    "function"
                };
                if n.name.eq_ignore_ascii_case(b"void") {
                    return compiler.err(
                        format!("A void {what} does not return a value, but #[\\NoDiscard] requires a return value"),
                        line_start,
                    );
                }
                if n.name.eq_ignore_ascii_case(b"never") {
                    return compiler.err(
                        format!("A never returning {what} does not return a value, but #[\\NoDiscard] requires a return value"),
                        line_start,
                    );
                }
            }
        }
    }
    // Parameters occupy the first CVs; the builder allocates none, so the
    // CV bookkeeping (`bound_cvs`, `note_cv_write`, `scalar_params`) of the
    // old loop has nothing to do here.
    let params_ast = node.params();
    let mut params = Vec::with_capacity(params_ast.len());
    // Required count: up to the last required parameter.
    let mut required = 0u32;
    for (i, p) in params_ast.iter().enumerate() {
        if p.default.is_none() && !p.variadic {
            required = u32::try_from(i + 1).unwrap_or(0);
        }
    }
    for (i, p) in params_ast.iter().enumerate() {
        if *p.name.name == *b"this" {
            return compiler.err("Cannot use $this as parameter", p.span.line);
        }
        if params
            .iter()
            .any(|q: &ParamInfo| q.name.as_bytes() == p.name.name.as_ref())
        {
            return compiler.err(
                format!("Redefinition of parameter ${}", p.name.as_str_lossy()),
                p.span.line,
            );
        }
        if is_superglobal_or_globals(&p.name.name) && *p.name.name != *b"GLOBALS" {
            return compiler.err(
                format!(
                    "Cannot re-assign auto-global variable ${}",
                    p.name.as_str_lossy()
                ),
                p.span.line,
            );
        }
        let mut ty = match &p.ty {
            Some(t) => Some(compiler.resolve_type(t)?),
            None => None,
        };
        // `zend_compile_params` compiles the default without constant
        // substitution.
        let saved_subst = std::mem::replace(&mut compiler.no_const_subst, true);
        let folded_default = p.default.as_ref().and_then(|d| compiler.try_fold(d));
        compiler.no_const_subst = saved_subst;
        // Implicit nullable (`Type $p = null`): widen mask and emit the 8.4
        // deprecation warning.
        let mut forced = false;
        if let (Some(t), Some(true)) = (&mut ty, folded_default.as_ref().map(Value::is_null)) {
            if p.modifiers.is_empty() && p.hooks.is_none() && !t.allows_null() && !t.is_mixed() {
                if t.mask & mask::VOID != 0 {
                    return compiler.err("Void can only be used as a standalone type", p.span.line);
                }
                if t.mask & mask::NEVER != 0 {
                    return compiler
                        .err("never can only be used as a standalone type", p.span.line);
                }
                t.mask |= mask::NULL;
                forced = true;
                compiler.warnings.push((
                    8192,
                    format!(
                        "{display_name}(): Implicitly marking parameter ${} as nullable is deprecated, the explicit nullable type must be used instead",
                        p.name.as_str_lossy()
                    ),
                    p.span.line,
                ));
            }
        }
        if let Some(t) = &ty {
            if t.mask & mask::VOID != 0 {
                return compiler.err("void cannot be used as a parameter type", p.span.line);
            }
            if t.mask & mask::NEVER != 0 {
                return compiler.err("never cannot be used as a parameter type", p.span.line);
            }
            if let Some(value) = &folded_default {
                if !t.accepts_default(value) {
                    return compiler.err(
                        format!(
                            "Cannot use {} as default value for parameter ${} of type {}",
                            value.type_name(),
                            p.name.as_str_lossy(),
                            t.to_php_string()
                        ),
                        p.span.line,
                    );
                }
            }
        }
        if p.variadic && p.default.is_some() {
            return compiler.err(
                "Variadic parameter cannot have a default value",
                p.span.line,
            );
        }
        // Promotion is a constructor's: a record is never one (methods are
        // not records), so a promoted parameter here is the old loop's
        // outside-a-constructor error.
        if !p.modifiers.is_empty() || p.hooks.is_some() {
            return compiler.err(
                "Cannot declare promoted property outside a constructor",
                p.span.line,
            );
        }
        // `zend_compile_params` sets `CG(zend_lineno)` to the parameter's
        // line first: its AST node's, that of its first child (the type,
        // else the variable).
        let param_line = crate::compiler::attrs::param_line(p);
        let attrs = compiler.attributes_at(&p.attributes, Some(param_line))?;
        compiler.validate_attributes(&attrs, target::PARAMETER, 0, None, false, param_line)?;
        if p.default.is_some() && !forced && u32::try_from(i).is_ok_and(|idx| idx < required) {
            let later = (required as usize)
                .checked_sub(1)
                .and_then(|r| params_ast.get(r))
                .map(|q| q.name.as_str_lossy().into_owned())
                .unwrap_or_default();
            compiler.warnings.push((
                8192,
                format!(
                    "{display_name}(): Optional parameter ${} declared before required parameter ${later} is implicitly treated as a required parameter",
                    p.name.as_str_lossy()
                ),
                p.span.line,
            ));
        }
        let default_expr = match &p.default {
            Some(d) => {
                // `CG(active_op_array)` is this function while compiling its
                // parameter defaults, so `__FUNCTION__` / `__METHOD__` inside
                // non-folded defaults (`new C(__FUNCTION__)`) resolve to it.
                let kind = if matches!(node, FnAst::Func(_)) {
                    FnKind::Function
                } else {
                    FnKind::Closure
                };
                compiler.active_fn.push(ActiveFn {
                    kind,
                    func_name: ZStr::from(host_name(record)),
                    method_name: ZStr::empty(),
                });
                let checked = compiler.check_const_expr(d, true);
                let saved_subst = std::mem::replace(&mut compiler.no_const_subst, true);
                let saved_pd = std::mem::replace(&mut compiler.in_param_default, true);
                let r = checked.and_then(|()| compiler.const_expr_zend(d));
                compiler.in_param_default = saved_pd;
                compiler.no_const_subst = saved_subst;
                compiler.active_fn.pop();
                Some(r?)
            }
            None => None,
        };
        params.push(ParamInfo {
            name: ZStr::from(p.name.name.as_ref()),
            by_ref: p.by_ref,
            variadic: p.variadic,
            ty,
            has_default: p.default.is_some(),
            default_text: p
                .default
                .as_ref()
                .map(|d| compiler.const_expr_text(d).into()),
            promote: 0,
            sensitive: attrs
                .iter()
                .any(|a| a.name.eq_ignore_ascii_case(b"SensitiveParameter")),
            default_expr: default_expr.map(crate::few::One::new),
            doc_comment: p.doc_comment.as_deref().map(ZStr::from),
            attributes: attrs.into(),
        });
    }
    // Closure uses after params: the record's `uses` (the `ZEND_BIND_LEXICAL`
    // operands the C-ops pass emitted, in binding order) with the CVs the old
    // compiler's numbering gives them — params are CVs `0..nparams`, and the
    // use loop allocates the rest in order. A PHP fatal (duplicate use names,
    // use of a param name) guarantees every lookup is new, so the arithmetic
    // is exact. `parent_cv` stays 0: only the old compiler's own passes read
    // it; the C-ops body reads the parent CV from the op's operand.
    let nparams = u32::try_from(params.len()).unwrap_or(u32::MAX);
    let uses: Vec<ClosureUse> = record
        .uses
        .iter()
        .flatten()
        .enumerate()
        .map(|(i, (name, by_ref, implicit))| ClosureUse {
            name: ZStr::from(name.as_slice()),
            by_ref: *by_ref,
            parent_cv: 0,
            cv: nparams + u32::try_from(i).unwrap_or(u32::MAX),
            implicit: *implicit,
        })
        .collect();
    let return_type = match node.return_type() {
        Some(t) => Some(compiler.resolve_type(t)?),
        None => None,
    };
    if let Some(rt) = &return_type {
        if node.by_ref() && rt.is_void() {
            compiler.warnings.push((
                8192,
                format!(
                    "{display_name}(): Returning by reference from a void function is deprecated"
                ),
                line_start,
            ));
        }
        if node.is_generator() {
            let ok = rt.mask & (mask::OBJECT | mask::ITERABLE) != 0
                || rt.is_mixed()
                || rt.classes.iter().any(|c| {
                    let l = c.to_ascii_lowercase();
                    matches!(l.as_bytes(), b"traversable" | b"iterator" | b"generator")
                });
            if !ok {
                return compiler.err(
                    format!(
                        "Generator return type must be a supertype of Generator, {} given",
                        rt.to_php_string()
                    ),
                    node.return_type().map_or(line_start, |t| t.span.line),
                );
            }
        }
    }
    let mut fl = 0;
    if !matches!(node, FnAst::Func(_)) {
        fl |= flags::CLOSURE;
    }
    if matches!(node, FnAst::Arrow(_)) {
        fl |= flags::ARROW;
    }
    if node.is_generator() {
        fl |= flags::GENERATOR;
    }
    if node.by_ref() {
        fl |= flags::RETURN_REF;
    }
    if node.is_static() {
        fl |= flags::STATIC;
    }
    if params.last().is_some_and(|p: &ParamInfo| p.variadic) {
        fl |= flags::VARIADIC;
    }
    if has(b"Deprecated") {
        fl |= flags::DEPRECATED;
    }
    if has(b"NoDiscard") {
        fl |= flags::NODISCARD;
    }
    // (`__FUNCTION__` and `__METHOD__` are the function's name, a
    // closure's too.)
    let own_name = || {
        let n = ZStr::from(host_name(record));
        (n.clone(), n)
    };
    let static_vars = match node {
        FnAst::Func(f) => collect_static_vars(&f.body, compiler, own_name()),
        FnAst::Closure(c) => collect_static_vars(&c.body, compiler, own_name()),
        FnAst::Arrow(_) => Vec::new(),
    };
    let num_statics = u32::try_from(static_vars.len()).unwrap_or(u32::MAX);
    // `Closure::__debugInfo` and reflection look up parameter / `use` CV names
    // by CV index (`0..nparams` for params, `nparams..` for `uses`).
    let mut cv_names: Vec<ZStr> = params.iter().map(|p| p.name.clone()).collect();
    cv_names.extend(uses.iter().map(|u| u.name.clone()));
    Ok(Fun::new(UserFunction {
        // (Interned: calls hold the same string, `declared_name`.)
        name: ZStr::from(host_name(record)).into_interned(),
        params: params.into(),
        required,
        return_type: return_type.map(crate::few::One::new),
        flags: fl,
        code: Code::new(OpArray {
            cv_names: cv_names.into(),
            filename: compiler.filename.clone(),
            num_statics,
            static_vars: static_vars.into(),
            decls: own,
            ..Default::default()
        }),
        line_start,
        line_end: node.line_end(),
        held_by: std::cell::Cell::default(),
        doc_comment: node.doc_comment().map(ZStr::from),
        own_statics: crate::func::Statics::default(),
        uses: uses.into(),
        class_name: class_name.cloned(),
        attributes: attributes.into(),
        hook_prop: None,
        call_shape: func::CallShape::default(),
    }))
}

/// Collects `static $x = init;` declarations directly inside `stmts` (stopping
/// at nested functions, closures, arrows, and class bodies), mirroring
/// `compiler/stmt.rs::compile_static` for reflection and `Closure::bindTo`.
/// An initializer is folded (`zend_compile_static_var`'s
/// `zend_eval_const_expr`) with `magic` the op array's `__FUNCTION__` and
/// `__METHOD__`.
fn collect_static_vars(
    stmts: &[ast::Stmt],
    compiler: &mut DeclMeta,
    magic: (ZStr, ZStr),
) -> Vec<StaticVarDecl> {
    struct StaticCollector<'a> {
        compiler: &'a DeclMeta,
        out: Vec<StaticVarDecl>,
    }
    impl Visitor for StaticCollector<'_> {
        fn visit_class(&mut self, _c: &ast::ClassDecl) {}
        fn visit_expr(&mut self, _e: &ast::Expr) {}
        fn visit_stmt(&mut self, s: &ast::Stmt) {
            match &s.kind {
                ast::StmtKind::Function(_) | ast::StmtKind::Class(_) => {}
                ast::StmtKind::Static(vars) => {
                    for sv in vars {
                        let init = match &sv.default {
                            Some(e) => self.compiler.try_fold(e),
                            None => Some(Value::Null),
                        };
                        self.out.push(StaticVarDecl {
                            name: ZStr::from(sv.name.name.as_ref()),
                            init,
                        });
                    }
                }
                _ => visit::walk_stmt(self, s),
            }
        }
    }
    let saved = compiler.static_magic.replace(magic);
    let mut v = StaticCollector {
        compiler,
        out: Vec::new(),
    };
    for st in stmts {
        v.visit_stmt(st);
    }
    let out = v.out;
    compiler.static_magic = saved;
    out
}

/// Overwrites a freshly built method or property-hook host's own declaration
/// table (and, when supplied for meta-mode methods, its `static_vars` /
/// `num_statics`) while its `Rc`s are still unique.
fn set_host_own_decls(
    host: &mut Fun,
    own: crate::func::Handle<DeclTable>,
    static_vars: Option<Vec<StaticVarDecl>>,
) {
    let uf =
        crate::func::Fun::get_mut(host).expect("freshly built method/hook host must be unique");
    let code =
        crate::func::Handle::get_mut(&mut uf.code).expect("freshly built host code must be unique");
    let data = code
        .data_mut()
        .expect("freshly built host op array must be unique");
    data.decls = own;
    if let Some(sv) = static_vars {
        data.num_statics = u32::try_from(sv.len()).unwrap_or(u32::MAX);
        data.static_vars = sv.into();
    }
}

/// Document-order AST walker that joins each declaration site in `program` to
/// its [`DeclRecorder`] entry by `start` byte, builds its host / [`ClassDecl`]
/// through a throwaway replay [`Compiler`], groups direct child declarations
/// into each body's own [`DeclTable`], and replays `const`-statement
/// attributes.
struct DeclWalker<'a, 'c> {
    recorder: &'a DeclRecorder,
    compiler: &'c mut DeclMeta,
    /// Record indices in [`DeclRecorder::functions`] keyed by `record.start`.
    fn_by_start: FxMap<u32, VecDeque<usize>>,
    /// Record indices in [`DeclRecorder::classes`] keyed by `record.start`.
    class_by_start: FxMap<u32, VecDeque<usize>>,
    /// Built function hosts + own tables, indexed by record position.
    built_fns: Vec<Option<BuiltFn>>,
    /// Built class declarations, indexed by record position.
    built_classes: Vec<Option<Rc<ClassDecl>>>,
    /// Attributes of attributed `const` statements, in statement order.
    const_attributes: Vec<Rc<Vec<AttributeInfo>>>,
    /// What the enclosing declaration bodies declare; empty at file/namespace
    /// top level (where the unit table itself is the scope).
    scopes: Vec<Scope>,
    /// True only for statements directly at file top level or directly inside
    /// a `namespace { ... }` body (controls `cflags::TOP_LEVEL`).
    at_top_level: bool,
    /// Sorted start bytes of every recorded function/closure/arrow/class for
    /// O(log N) subtree pruning.
    decl_starts: Vec<u32>,
    /// Number of recorded function/class entries not yet joined.
    remaining_decls: usize,
    /// Shared empty own-table for decl-free method bodies.
    empty_decls: crate::func::Handle<DeclTable>,
    /// First compile error encountered during host/class/const-attr replay.
    error: Option<CompileError>,
}

/// The functions and classes a body declares, so far.
#[derive(Default)]
struct Scope {
    functions: Vec<Fun>,
    classes: Vec<Rc<ClassDecl>>,
}

impl<'a, 'c> DeclWalker<'a, 'c> {
    fn new(recorder: &'a DeclRecorder, compiler: &'c mut DeclMeta) -> Self {
        let mut fn_by_start: FxMap<u32, VecDeque<usize>> = FxMap::default();
        let mut decl_starts = Vec::with_capacity(recorder.functions.len() + recorder.classes.len());
        for (i, r) in recorder.functions.iter().enumerate() {
            fn_by_start.entry(r.start).or_default().push_back(i);
            decl_starts.push(r.start);
        }
        let mut class_by_start: FxMap<u32, VecDeque<usize>> = FxMap::default();
        for (i, r) in recorder.classes.iter().enumerate() {
            class_by_start.entry(r.start).or_default().push_back(i);
            decl_starts.push(r.start);
        }
        decl_starts.sort_unstable();
        decl_starts.dedup();
        let remaining_decls = recorder.functions.len() + recorder.classes.len();
        Self {
            recorder,
            compiler,
            fn_by_start,
            class_by_start,
            built_fns: (0..recorder.functions.len()).map(|_| None).collect(),
            built_classes: (0..recorder.classes.len()).map(|_| None).collect(),
            const_attributes: Vec::with_capacity(recorder.const_attributes.len()),
            scopes: Vec::new(),
            at_top_level: true,
            decl_starts,
            remaining_decls,
            empty_decls: crate::func::Handle::new(DeclTable::default()),
            error: None,
        }
    }

    /// The table of the innermost body, which ends here.
    fn leave_scope(&mut self) -> crate::func::Handle<DeclTable> {
        let Scope { functions, classes } = self.scopes.pop().unwrap_or_default();
        let table = DeclTable::default();
        table.functions.fill(functions);
        table.classes.fill(classes);
        crate::func::Handle::new(table)
    }

    fn take_fn_record(&mut self, start: u32) -> Option<usize> {
        let idx = self.fn_by_start.get_mut(&start)?.pop_front()?;
        self.remaining_decls -= 1;
        Some(idx)
    }

    fn take_class_record(&mut self, start: u32) -> Option<usize> {
        let idx = self.class_by_start.get_mut(&start)?.pop_front()?;
        self.remaining_decls -= 1;
        Some(idx)
    }

    fn has_decl_in_span(&self, lo: u32, hi: u32) -> bool {
        if self.remaining_decls == 0 {
            return false;
        }
        let idx = self.decl_starts.partition_point(|&s| s < lo);
        self.decl_starts.get(idx).is_some_and(|&s| s <= hi)
    }

    fn walk_attrs(&mut self, attrs: &[ast::AttributeGroup]) {
        for g in attrs {
            for a in &g.attributes {
                if let Some(args) = &a.args {
                    visit::walk_args(self, args);
                    if self.error.is_some() {
                        return;
                    }
                }
            }
        }
    }

    fn walk_prop_hooks(
        &mut self,
        props: &mut [PropDecl],
        prop_name: &[u8],
        hooks: &[ast::PropertyHook],
    ) {
        let prop_idx = props.iter().position(|p| p.name.as_bytes() == prop_name);
        for h in hooks {
            if self.error.is_some() {
                return;
            }
            self.walk_attrs(&h.attributes);
            if let Some(ps) = &h.params {
                for p in ps {
                    self.walk_attrs(&p.attributes);
                    if let Some(d) = &p.default {
                        self.visit_expr(d);
                    }
                }
            }
            if matches!(h.body, ast::HookBody::None) {
                continue;
            }
            self.scopes.push(Scope::default());
            match &h.body {
                ast::HookBody::None => {}
                ast::HookBody::Block(stmts) => {
                    for st in stmts {
                        self.visit_stmt(st);
                        if self.error.is_some() {
                            break;
                        }
                    }
                }
                ast::HookBody::Expr(e) => self.visit_expr(e),
            }
            let own = self.leave_scope();
            if self.error.is_some() {
                return;
            }
            if let Some(pi) = prop_idx {
                if let Some(ph_rc) = props[pi].hooks.as_mut() {
                    let ph = Rc::get_mut(ph_rc).expect("freshly built PropHooks must be unique");
                    let slot = if h.name.name.eq_ignore_ascii_case(b"get") {
                        ph.get.as_mut()
                    } else if h.name.name.eq_ignore_ascii_case(b"set") {
                        ph.set.as_mut()
                    } else {
                        None
                    };
                    if let Some(host) = slot {
                        set_host_own_decls(host, own, None);
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_lines)]
    fn walk_class_decl(&mut self, cd: &ast::ClassDecl, join_start: u32, is_anon: bool) {
        if self.error.is_some() {
            return;
        }
        let Some(rec_idx) = self.take_class_record(join_start) else {
            return;
        };
        let top_level = !is_anon && self.at_top_level;
        let anon_override = is_anon.then(|| self.recorder.classes[rec_idx].name.as_slice());

        let mut decl = match self
            .compiler
            .build_class_decl(cd, is_anon, top_level, anon_override)
        {
            Ok(d) => d,
            Err(e) => {
                self.error = Some(e);
                return;
            }
        };
        // Keep `compiler.warnings` (class/member/type deprecations) so
        // standalone single-compile units surface the exact same diagnostics.

        self.compiler.classes.push(ClassCtx {
            name: decl.name.clone(),
            parent: decl.parent.clone(),
            is_trait: decl.kind == ClassKind::Trait,
            is_interface: decl.kind == ClassKind::Interface,
            is_anon,
            ct_consts: Vec::new(),
        });
        let saved_top = std::mem::replace(&mut self.at_top_level, false);

        self.walk_attrs(&cd.attributes);
        let mut used_methods = vec![false; decl.methods.len()];
        let mut next_const = 0;
        for m in &cd.members {
            if self.error.is_some() {
                break;
            }
            match &m.kind {
                ast::ClassMemberKind::Property(pg) => {
                    self.walk_attrs(&pg.attributes);
                    for p in &pg.props {
                        if let Some(d) = &p.default {
                            self.visit_expr(d);
                        }
                        if let Some(hooks) = &p.hooks {
                            self.walk_prop_hooks(&mut decl.props, &p.name.name, hooks);
                        }
                    }
                }
                ast::ClassMemberKind::Const(cg) => {
                    self.walk_attrs(&cg.attributes);
                    for c in &cg.consts {
                        self.visit_expr(&c.value);
                        // Declared now: the methods below substitute it
                        // (`CG(active_class_entry)->constants_table`).
                        let value = decl
                            .consts
                            .get(next_const)
                            .and_then(crate::compiler::ct_eval::declared_const_value);
                        if let (Some(v), Some(cls)) = (value, self.compiler.classes.last_mut()) {
                            cls.ct_consts
                                .push((decl.consts[next_const].name.clone(), v));
                        }
                        next_const += 1;
                    }
                }
                ast::ClassMemberKind::EnumCase(ec) => {
                    self.walk_attrs(&ec.attributes);
                    if let Some(v) = &ec.value {
                        self.visit_expr(v);
                    }
                }
                ast::ClassMemberKind::Method(md) => {
                    // (A method's op array is no closure.)
                    let saved_closure =
                        std::mem::replace(&mut self.compiler.in_closure_op_array, false);
                    self.walk_attrs(&md.attributes);
                    for p in &md.params {
                        self.walk_attrs(&p.attributes);
                        if let Some(d) = &p.default {
                            self.visit_expr(d);
                        }
                        if let Some(hooks) = &p.hooks {
                            self.walk_prop_hooks(&mut decl.props, &p.name.name, hooks);
                        }
                    }
                    if let Some(body) = &md.body {
                        let lo = u32::try_from(md.span.lo()).unwrap_or(u32::MAX);
                        let hi = u32::try_from(md.span.hi()).unwrap_or(u32::MAX);
                        let own = if self.has_decl_in_span(lo, hi) {
                            self.scopes.push(Scope::default());
                            for st in body {
                                self.visit_stmt(st);
                                if self.error.is_some() {
                                    break;
                                }
                            }
                            let own = self.leave_scope();
                            own
                        } else {
                            self.empty_decls.clone()
                        };
                        if self.error.is_none() {
                            if let Some(idx) =
                                decl.methods.iter().enumerate().position(|(i, dm)| {
                                    !used_methods[i]
                                        && dm.name.as_bytes().eq_ignore_ascii_case(&md.name.name)
                                })
                            {
                                used_methods[idx] = true;
                                let method = ZStr::from(&md.name.name[..]);
                                let full = ZStr::from(
                                    [decl.name.as_bytes(), b"::", method.as_bytes()].concat(),
                                );
                                let sv = collect_static_vars(body, self.compiler, (method, full));
                                set_host_own_decls(&mut decl.methods[idx].func, own, Some(sv));
                            }
                        }
                    }
                    self.compiler.in_closure_op_array = saved_closure;
                }
                ast::ClassMemberKind::TraitUse(_) => {}
            }
        }

        self.at_top_level = saved_top;
        self.compiler.classes.pop();

        if self.error.is_some() {
            return;
        }
        // Compiled: a top-level class C links now is in `CG(class_table)`
        // for the rest of the file.
        self.compiler.note_early_bound(&decl, rec_idx, top_level);

        let decl_rc = Rc::new(decl);
        if let Some(parent) = self.scopes.last_mut() {
            parent.classes.push(decl_rc.clone());
        }
        self.built_classes[rec_idx] = Some(decl_rc);
    }

    fn finish_fn_host(
        &mut self,
        rec_idx: usize,
        node: &FnAst<'_>,
        own: crate::func::Handle<DeclTable>,
        class_name: Option<&ZStr>,
    ) {
        let record = &self.recorder.functions[rec_idx];
        match build_fn_host(record, node, own.clone(), class_name, self.compiler) {
            Ok(host) => {
                if let Some(parent) = self.scopes.last_mut() {
                    parent.functions.push(host.clone());
                }
                self.built_fns[rec_idx] = Some(BuiltFn { host, own });
            }
            Err(e) => self.error = Some(e),
        }
    }
}

impl Visitor for DeclWalker<'_, '_> {
    #[allow(clippy::too_many_lines)]
    fn visit_stmt(&mut self, s: &ast::Stmt) {
        if self.error.is_some() {
            return;
        }
        match &s.kind {
            ast::StmtKind::Namespace { name, body } => {
                self.compiler.namespace = name.as_ref().map(|n| n.name.clone()).unwrap_or_default();
                self.compiler.class_uses.clear();
                self.compiler.fn_uses.clear();
                self.compiler.const_uses.clear();
                self.compiler.seen_symbols.clear();
                if let Some(b) = body {
                    for st in b {
                        self.visit_stmt(st);
                        if self.error.is_some() {
                            return;
                        }
                    }
                    self.compiler.namespace.clear();
                    self.compiler.class_uses.clear();
                    self.compiler.fn_uses.clear();
                    self.compiler.const_uses.clear();
                    self.compiler.seen_symbols.clear();
                }
            }
            ast::StmtKind::Use { kind, uses } => {
                for u in uses {
                    let alias = u.alias.as_ref().map(|a| &a.name[..]);
                    if let Err(e) = self
                        .compiler
                        .add_use(*kind, &u.name.name, alias, u.span.line)
                    {
                        self.error = Some(e);
                        return;
                    }
                }
            }
            ast::StmtKind::GroupUse { kind, prefix, uses } => {
                for u in uses {
                    let k = kind.unwrap_or(u.kind);
                    let full = concat_names(&prefix.name, &u.name.name);
                    let alias = u.alias.as_ref().map(|a| &a.name[..]);
                    if let Err(e) = self.compiler.add_use(k, &full, alias, u.span.line) {
                        self.error = Some(e);
                        return;
                    }
                }
            }
            ast::StmtKind::Function(fd) => {
                let Some(rec_idx) = self.take_fn_record(fd.span.start) else {
                    return;
                };
                // `zend_compile_func_decl`: the unqualified name must not name
                // a different function imported by `use function`.
                let full_name = self.compiler.ns_prefixed_pub(&fd.name.name);
                let lc = full_name.to_ascii_lowercase();
                if self
                    .compiler
                    .fn_uses
                    .get(&fd.name.name.to_ascii_lowercase())
                    .is_some_and(|import| !import.eq_ignore_ascii_case(&lc))
                {
                    self.error = self
                        .compiler
                        .err::<()>(
                            format!(
                                "Cannot redeclare function {}() (previously declared as local import)",
                                php_runtime::message::text(&full_name)
                            ),
                            fd.span.line,
                        )
                        .err();
                    return;
                }
                self.compiler
                    .register_seen_symbol(lc, crate::compiler::SYMBOL_FUNCTION);

                let saved_top = std::mem::replace(&mut self.at_top_level, false);
                let saved_classes = std::mem::take(&mut self.compiler.classes);
                let saved_closure =
                    std::mem::replace(&mut self.compiler.in_closure_op_array, false);

                self.walk_attrs(&fd.attributes);
                for p in &fd.params {
                    self.walk_attrs(&p.attributes);
                    if let Some(d) = &p.default {
                        self.visit_expr(d);
                    }
                }

                self.scopes.push(Scope::default());
                for st in &fd.body {
                    self.visit_stmt(st);
                    if self.error.is_some() {
                        break;
                    }
                }
                let own = self.leave_scope();
                self.at_top_level = saved_top;

                if self.error.is_none() {
                    self.finish_fn_host(rec_idx, &FnAst::Func(fd), own, None);
                }
                self.compiler.in_closure_op_array = saved_closure;
                self.compiler.classes = saved_classes;
            }
            ast::StmtKind::Class(cd) => {
                // Named-class records join on the enclosing statement's start
                // byte; never route through `visit_class` (reserved for
                // anonymous classes).
                self.walk_class_decl(cd, s.span.start, false);
            }
            ast::StmtKind::Const { consts, attributes } => {
                self.walk_attrs(attributes);
                for c in consts {
                    let full = self.compiler.ns_prefixed_pub(&c.name.name);
                    if let Err(e) =
                        self.compiler
                            .check_const_decl_name(&c.name.name, &full, c.span.line)
                    {
                        self.error = Some(e);
                        return;
                    }
                    if let Err(e) = self.compiler.check_const_expr(&c.value, true) {
                        self.error = Some(e);
                        return;
                    }
                    self.visit_expr(&c.value);
                    if self.error.is_some() {
                        return;
                    }
                }
                if !attributes.is_empty() {
                    if consts.len() > 1 {
                        let line = consts.first().map_or(s.span.line, |c| c.span.line);
                        self.error = self
                            .compiler
                            .err::<()>(
                                "Cannot apply attributes to multiple constants at once",
                                line,
                            )
                            .err();
                        return;
                    }
                    // (`CG(zend_lineno)` is the statement's line, the first
                    // constant's name's.)
                    let line = consts.first().map_or(s.span.line, |c| c.span.line);
                    match self.compiler.attributes_at(attributes, Some(line)) {
                        Ok(list) => {
                            if let Err(e) = self.compiler.validate_attributes(
                                &list,
                                target::CONSTANT,
                                0,
                                None,
                                false,
                                line,
                            ) {
                                self.error = Some(e);
                                return;
                            }
                            self.const_attributes.push(Rc::new(list));
                        }
                        Err(e) => self.error = Some(e),
                    }
                }
            }
            _ => {
                if self.remaining_decls == 0 {
                    return;
                }
                let saved_top = std::mem::replace(&mut self.at_top_level, false);
                visit::walk_stmt(self, s);
                self.at_top_level = saved_top;
            }
        }
    }

    fn visit_expr(&mut self, e: &ast::Expr) {
        if self.error.is_some() || self.remaining_decls == 0 {
            return;
        }
        let lo = u32::try_from(e.span.lo()).unwrap_or(u32::MAX);
        let hi = u32::try_from(e.span.hi()).unwrap_or(u32::MAX);
        if !self.has_decl_in_span(lo, hi) {
            return;
        }
        match &e.kind {
            ast::ExprKind::Closure(c) => {
                let Some(rec_idx) = self.take_fn_record(c.span.start) else {
                    return;
                };
                let saved_top = std::mem::replace(&mut self.at_top_level, false);
                let saved_closure = std::mem::replace(&mut self.compiler.in_closure_op_array, true);
                self.walk_attrs(&c.attributes);
                for p in &c.params {
                    self.walk_attrs(&p.attributes);
                    if let Some(d) = &p.default {
                        self.visit_expr(d);
                    }
                }
                self.scopes.push(Scope::default());
                for st in &c.body {
                    self.visit_stmt(st);
                    if self.error.is_some() {
                        break;
                    }
                }
                let own = self.leave_scope();
                self.at_top_level = saved_top;

                if self.error.is_none() {
                    let class_name = self.compiler.current_class().map(|cls| cls.name.clone());
                    self.finish_fn_host(rec_idx, &FnAst::Closure(c), own, class_name.as_ref());
                }
                self.compiler.in_closure_op_array = saved_closure;
            }
            ast::ExprKind::ArrowFn(a) => {
                let Some(rec_idx) = self.take_fn_record(a.span.start) else {
                    return;
                };
                let saved_top = std::mem::replace(&mut self.at_top_level, false);
                let saved_closure = std::mem::replace(&mut self.compiler.in_closure_op_array, true);
                self.walk_attrs(&a.attributes);
                for p in &a.params {
                    self.walk_attrs(&p.attributes);
                    if let Some(d) = &p.default {
                        self.visit_expr(d);
                    }
                }
                self.scopes.push(Scope::default());
                self.visit_expr(&a.body);
                let own = self.leave_scope();
                self.at_top_level = saved_top;

                if self.error.is_none() {
                    let class_name = self.compiler.current_class().map(|cls| cls.name.clone());
                    self.finish_fn_host(rec_idx, &FnAst::Arrow(a), own, class_name.as_ref());
                }
                self.compiler.in_closure_op_array = saved_closure;
            }
            _ => visit::walk_expr(self, e),
        }
    }

    fn visit_class(&mut self, cd: &ast::ClassDecl) {
        // Only anonymous classes (`New::Anonymous`) reach `visit_class`; named
        // classes are intercepted in `visit_stmt`.
        self.walk_class_decl(cd, cd.span.start, true);
    }
}

/// Builds every declaration artifact of a file (unit [`DeclTable`], function
/// hosts + own tables, [`ClassDecl`]s, hoisted index lists, and
/// `const`-statement attributes) from the C-ops pass's [`DeclRecorder`] and
/// the parsed AST.
pub(crate) fn build_decls(
    program: &ast::Program,
    source: Rc<[u8]>,
    mut opts: CompileOptions,
    recorder: &DeclRecorder,
    class_table: Option<crate::compiler::ct_eval::CtClassTable>,
) -> CResult<BuiltDecls> {
    let mut compiler = DeclMeta::new(program, source, &opts);
    compiler.class_table = class_table;
    // (Taken: no holder of the values is left once the file is compiled.)
    compiler.body_class_consts = std::mem::take(&mut opts.body_class_consts)
        .into_iter()
        .map(|(class, name, v)| ((class, name), v))
        .collect();
    for w in &program.warnings {
        let level = match w.level {
            ast::DiagnosticLevel::CompileWarning => 128,
            ast::DiagnosticLevel::Deprecated => 8192,
            ast::DiagnosticLevel::Warning => 2,
        };
        compiler.warnings.push((level, w.message.clone(), w.line));
    }
    let mut walker = DeclWalker::new(recorder, &mut compiler);
    for st in &program.statements {
        walker.visit_stmt(st);
        if let Some(err) = walker.error.take() {
            return Err(err);
        }
    }
    if let Some(err) = walker.error.take() {
        return Err(err);
    }

    let functions: Vec<BuiltFn> = walker
        .built_fns
        .into_iter()
        .enumerate()
        .map(|(i, slot)| {
            slot.unwrap_or_else(|| {
                let r = &recorder.functions[i];
                panic!(
                    "function record {i} ({} at byte {}) was not joined to an AST node",
                    php_runtime::message::text(host_name(r)),
                    r.start
                )
            })
        })
        .collect();
    let classes: Vec<Rc<ClassDecl>> = walker
        .built_classes
        .into_iter()
        .enumerate()
        .map(|(i, slot)| {
            slot.unwrap_or_else(|| {
                let r = &recorder.classes[i];
                panic!(
                    "class record {i} ({} at byte {}) was not joined to an AST node",
                    php_runtime::message::text(&r.name),
                    r.start
                )
            })
        })
        .collect();
    assert_eq!(
        walker.const_attributes.len(),
        recorder.const_attributes.len(),
        "const_attributes replay count does not match DeclRecorder"
    );

    let fn_hosts: Vec<Fun> = functions.iter().map(|b| b.host.clone()).collect();
    let table = place_table(recorder, &fn_hosts, &classes, &walker.const_attributes);
    let hoisted_functions = hoisted_function_indices(recorder);
    let hoisted_classes = hoisted_class_indices(recorder, &classes);
    let mut warnings = std::mem::take(&mut compiler.warnings);
    // Keep parser warnings (already in `compiler.warnings`) ahead of compile
    // warnings, and sort `recorder.warnings` stably by line so method warnings
    // (compiled before top-level functions in the standalone pass) appear in
    // source order.
    let mut rec_warnings = recorder.warnings.clone();
    rec_warnings.sort_by_key(|w| w.2);
    warnings.extend(rec_warnings);
    let main_statics = collect_static_vars(
        &program.statements,
        &mut compiler,
        (ZStr::empty(), ZStr::empty()),
    );
    let main_num_statics = u32::try_from(main_statics.len()).unwrap_or(u32::MAX);

    Ok(BuiltDecls {
        table,
        hoisted_functions,
        hoisted_classes,
        functions,
        classes,
        warnings,
        main_num_statics,
    })
}

/// Builds the declaration table for closures (and any nested declarations
/// inside them) declared within a single constant expression `expr`.
pub(crate) fn build_const_expr_decls(
    expr: &ast::Expr,
    meta: &mut DeclMeta,
    recorder: &DeclRecorder,
) -> CResult<BuiltDecls> {
    let mut walker = DeclWalker::new(recorder, meta);
    walker.at_top_level = false;
    walker.visit_expr(expr);
    if let Some(err) = walker.error.take() {
        return Err(err);
    }
    let functions: Vec<BuiltFn> = walker
        .built_fns
        .into_iter()
        .enumerate()
        .map(|(i, slot)| {
            slot.unwrap_or_else(|| {
                let r = &recorder.functions[i];
                panic!(
                    "const-expr function record {i} ({} at byte {}) was not joined to an AST node",
                    php_runtime::message::text(host_name(r)),
                    r.start
                )
            })
        })
        .collect();
    let classes: Vec<Rc<ClassDecl>> = walker
        .built_classes
        .into_iter()
        .enumerate()
        .map(|(i, slot)| {
            slot.unwrap_or_else(|| {
                let r = &recorder.classes[i];
                panic!(
                    "const-expr class record {i} ({} at byte {}) was not joined to an AST node",
                    php_runtime::message::text(&r.name),
                    r.start
                )
            })
        })
        .collect();
    let fn_hosts: Vec<Fun> = functions.iter().map(|b| b.host.clone()).collect();
    let table = place_table(recorder, &fn_hosts, &classes, &walker.const_attributes);
    Ok(BuiltDecls {
        table,
        hoisted_functions: Vec::new(),
        hoisted_classes: Vec::new(),
        functions,
        classes,
        warnings: Vec::new(),
        main_num_statics: 0,
    })
}

/// Synthesizes the main-script [`UserFunction`] host matching the old
/// `Compiler::finish_unit` envelope: empty name, `decls` pointing to the unit
/// table (`Rc::ptr_eq`), empty params/uses/attributes, `line_start: 1`,
/// `line_end: 0`. The C-ops pass attaches the real Zend op array onto
/// `main.code.zend`.
pub(crate) fn build_main_host(
    decls: crate::func::Handle<DeclTable>,
    filename: ZStr,
    strict_types: bool,
    num_statics: u32,
) -> Fun {
    Fun::new(UserFunction {
        name: ZStr::empty(),
        params: crate::few::Few::default(),
        required: 0,
        return_type: None,
        flags: 0,
        code: Code::new(OpArray {
            filename,
            strict_types,
            num_statics,
            decls,
            ..Default::default()
        }),
        line_start: 1,
        line_end: 0,
        held_by: std::cell::Cell::default(),
        doc_comment: None,
        own_statics: crate::func::Statics::default(),
        uses: crate::few::Few::default(),
        class_name: None,
        attributes: crate::few::Few::new(),
        hook_prop: None,
        call_shape: func::CallShape::default(),
    })
}

/// Assembles a [`CompiledUnit`] from [`BuiltDecls`], a synthesized main host,
/// and the post-unit anonymous-class counter.
pub(crate) fn build_unit_from_decls(built: BuiltDecls, main: Fun, anon_end: u32) -> CompiledUnit {
    CompiledUnit {
        main,
        hoisted_functions: built.hoisted_functions,
        hoisted_classes: built.hoisted_classes,
        decls: built.table,
        warnings: built.warnings,
        anon_end,
        meta: UnitMeta::default(),
        in_script_cache: Cell::new(false),
        brief: std::cell::OnceCell::new(),
        ct_asked: Vec::new(),
        lease: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiler::CompileOptions;
    use crate::func::CallShape;
    use crate::opcode::{Code, OpArray};
    use php_runtime::ZStr;

    fn dummy_host(name: &str) -> Fun {
        Fun::new(UserFunction {
            name: ZStr::from(name),
            params: crate::few::Few::default(),
            required: 0,
            return_type: None,
            flags: 0,
            code: Code::new(OpArray::default()),
            line_start: 1,
            line_end: 1,
            held_by: std::cell::Cell::default(),
            doc_comment: None,
            own_statics: crate::func::Statics::default(),
            uses: crate::few::Few::default(),
            class_name: None,
            attributes: crate::few::Few::new(),
            hook_prop: None,
            call_shape: CallShape::default(),
        })
    }

    fn fn_record(lc: &[u8], name: &[u8], idx: Option<u32>, nested: bool) -> FnRecord {
        FnRecord {
            lc: lc.to_vec(),
            name: name.to_vec(),
            line: 1,
            idx,
            uses: None,
            start: 0,
            nested,
        }
    }

    #[test]
    fn host_name_keeps_the_declared_name_and_takes_a_closure_s_lc() {
        let named = fn_record(b"ns\\f", b"ns\\f", None, false);
        assert_eq!(host_name(&named), b"ns\\f");
        // A closure: `name` empty, `lc` the synthesized name verbatim (exact
        // case — it feeds runtime errors and reflection).
        let closure = fn_record(b"{closure:#0fn()...}", b"", Some(0), true);
        assert_eq!(host_name(&closure), b"{closure:#0fn()...}");
    }

    #[test]
    fn table_follows_record_order_and_the_emitted_indices() {
        let recorder = DeclRecorder {
            functions: vec![
                fn_record(b"inner", b"inner", Some(0), true),
                fn_record(b"outer", b"outer", Some(1), true),
                fn_record(b"top", b"top", None, false),
            ],
            classes: Vec::new(),
            const_attributes: Vec::new(),
            closure_starts: vec![(10, 0), (20, 1)],
            anon_class_starts: vec![(30, 0)],
            warnings: Vec::new(),
        };
        let hosts: Vec<Fun> = (0..3).map(|i| dummy_host(&format!("h{i}"))).collect();
        let table = place_table(&recorder, &hosts, &[], &[]);
        let names: Vec<Vec<u8>> = table
            .functions
            .iter()
            .map(|h| h.name.as_bytes().to_vec())
            .collect();
        assert_eq!(names, vec![b"h0".to_vec(), b"h1".to_vec(), b"h2".to_vec()]);
        assert_eq!(*table.closure_starts, vec![(10, 0), (20, 1)]);
        assert_eq!(*table.anon_class_starts, vec![(30, 0)]);
    }

    #[test]
    #[should_panic(expected = "is not its unit-table position")]
    fn a_misplaced_emitted_index_panics() {
        let recorder = DeclRecorder {
            functions: vec![
                fn_record(b"a", b"a", Some(3), true),
                fn_record(b"b", b"b", None, true),
            ],
            classes: Vec::new(),
            const_attributes: Vec::new(),
            closure_starts: Vec::new(),
            anon_class_starts: Vec::new(),
            warnings: Vec::new(),
        };
        let hosts: Vec<Fun> = (0..2).map(|i| dummy_host(&format!("h{i}"))).collect();
        let _ = place_table(&recorder, &hosts, &[], &[]);
    }

    #[test]
    fn hoisted_lists_take_the_unnested_records() {
        let recorder = DeclRecorder {
            functions: vec![
                fn_record(b"inner", b"inner", None, true),
                fn_record(b"top", b"top", None, false),
                fn_record(b"also_top", b"also_top", None, false),
            ],
            classes: Vec::new(),
            const_attributes: Vec::new(),
            closure_starts: Vec::new(),
            anon_class_starts: Vec::new(),
            warnings: Vec::new(),
        };
        assert_eq!(hoisted_function_indices(&recorder), vec![1, 2]);
    }

    // -- `build_fn_host` over real ASTs ----------------------------------

    /// Parses `src` and replays it into the throwaway compiler the builder
    /// uses for name resolution and constant folding.
    fn replay(src: &str) -> (ast::Program, DeclMeta) {
        let program = php_parser::parse(src.as_bytes(), &php_parser::ParseOptions::default())
            .expect("parses");
        let opts = CompileOptions {
            filename: "t.php".into(),
            ..CompileOptions::default()
        };
        let meta = DeclMeta::new(&program, Rc::from(src.as_bytes()), &opts);
        (program, meta)
    }

    /// The first top-level `function` statement's declaration.
    fn first_func(program: &ast::Program) -> &ast::FunctionDecl {
        for s in &program.statements {
            if let ast::StmtKind::Function(f) = &s.kind {
                return f;
            }
        }
        panic!("no function statement");
    }

    fn empty_table() -> crate::func::Handle<DeclTable> {
        crate::func::Handle::new(DeclTable::default())
    }

    #[test]
    fn fn_host_carries_params_types_defaults_and_lines() {
        let src = "<?php\n/** doc */\nfunction f(int $a, string $b = 'x', ...$rest) {}\n";
        let (program, mut c) = replay(src);
        let rec = fn_record(b"f", b"f", None, false);
        let host = build_fn_host(
            &rec,
            &FnAst::Func(first_func(&program)),
            empty_table(),
            None,
            &mut c,
        )
        .expect("builds");
        assert_eq!(host.name.as_bytes(), b"f");
        assert_eq!(host.required, 1);
        assert_eq!(host.params.len(), 3);
        assert_eq!(host.params[0].name.as_bytes(), b"a");
        let ty = host.params[0].ty.as_ref().expect("typed");
        assert_eq!(ty.to_php_string(), "int");
        assert!(host.params[1].has_default);
        assert_eq!(host.params[1].default_text(), Some("'x'"));
        assert!(host.params[2].variadic);
        assert!(host.flags & flags::VARIADIC != 0);
        assert_eq!(
            host.doc_comment.as_ref().map(ZStr::as_bytes),
            Some(&b"/** doc */"[..]),
            "the doc comment as written, delimiters included"
        );
        // Lines come from the AST node: the `function` keyword's line and the
        // closing brace's.
        assert_eq!(host.line_start, 3);
        assert!(host.line_end >= host.line_start);
        // An empty op array over its own (empty) table.
        let own = empty_table();
        let host2 = build_fn_host(
            &rec,
            &FnAst::Func(first_func(&program)),
            own.clone(),
            None,
            &mut c,
        )
        .expect("builds");
        let table = &host2.code.decls;
        assert!(
            crate::func::Handle::ptr_eq(table, &own),
            "the own table is the code's decls"
        );
        assert!(table.functions.is_empty());
    }

    #[test]
    fn closure_host_flags_uses_and_static() {
        // A `static function ($a) use (&$g, $h): void {...}` bound to a
        // variable — the AST node is `ExprKind::Closure`.
        let src = "<?php\n$g = 1; $h = 2;\n$c = static function ($a) use (&$g, $h) {};\n";
        let (program, mut c) = replay(src);
        let closure = match &program.statements[2].kind {
            ast::StmtKind::Expr(ast::Expr {
                kind: ast::ExprKind::Assign { value, .. },
                ..
            }) => match &value.kind {
                ast::ExprKind::Closure(cl) => cl,
                _ => panic!("not a closure"),
            },
            _ => panic!("not an assignment"),
        };
        let rec = FnRecord {
            lc: b"{closure:#02f()...}".to_vec(),
            name: Vec::new(),
            line: 3,
            idx: Some(0),
            uses: Some(vec![
                (b"g".to_vec(), true, false),
                (b"h".to_vec(), false, true),
            ]),
            start: 0,
            nested: false,
        };
        let host = build_fn_host(&rec, &FnAst::Closure(closure), empty_table(), None, &mut c)
            .expect("builds");
        assert_eq!(
            host.name.as_bytes(),
            b"{closure:#02f()...}",
            "the record's synthesized name, verbatim"
        );
        assert!(host.flags & flags::CLOSURE != 0);
        assert!(host.flags & flags::STATIC != 0, "static closure");
        assert_eq!(host.params.len(), 1);
        // CVs continue after the params, in use order; the flags per use.
        let uses: Vec<(&[u8], bool, u32, bool)> = host
            .uses
            .iter()
            .map(|u| (u.name.as_bytes(), u.by_ref, u.cv, u.implicit))
            .collect();
        assert_eq!(
            uses,
            vec![
                (b"g".as_slice(), true, 1, false),
                (b"h".as_slice(), false, 2, true)
            ]
        );
    }

    #[test]
    fn arrow_host_carries_the_arrow_flag() {
        let src = "<?php\n$a = 1;\n$f = fn($x) => $x + $a;\n";
        let (program, mut c) = replay(src);
        let arrow = match &program.statements[1].kind {
            ast::StmtKind::Expr(ast::Expr {
                kind: ast::ExprKind::Assign { value, .. },
                ..
            }) => match &value.kind {
                ast::ExprKind::ArrowFn(a) => a,
                _ => panic!("not an arrow fn"),
            },
            _ => panic!("not an assignment"),
        };
        let rec = fn_record(b"", b"", Some(0), true);
        let host =
            build_fn_host(&rec, &FnAst::Arrow(arrow), empty_table(), None, &mut c).expect("builds");
        assert!(host.flags & flags::CLOSURE != 0);
        assert!(host.flags & flags::ARROW != 0);
        assert!(host.flags & flags::CLOSURE != 0 && host.flags & flags::ARROW != 0);
    }

    #[test]
    fn implicit_nullable_default_widens_the_param_type() {
        let src = "<?php\nfunction f(string $s = null) {}\n";
        let (program, mut c) = replay(src);
        let rec = fn_record(b"f", b"f", None, false);
        let host = build_fn_host(
            &rec,
            &FnAst::Func(first_func(&program)),
            empty_table(),
            None,
            &mut c,
        )
        .expect("builds");
        let ty = host.params[0].ty.as_ref().expect("typed");
        assert!(ty.allows_null(), "Type $s = null widens to ?Type");
        assert!(!ty.is_pure_intersection());
    }

    #[test]
    fn generator_return_type_must_admit_generator() {
        let src = "<?php\nfunction f(): int { yield 1; }\n";
        let (program, mut c) = replay(src);
        let rec = fn_record(b"f", b"f", None, false);
        let e = build_fn_host(
            &rec,
            &FnAst::Func(first_func(&program)),
            empty_table(),
            None,
            &mut c,
        )
        .expect_err("int is not a supertype of Generator");
        assert!(
            e.message
                .contains("Generator return type must be a supertype"),
            "{}",
            e.message
        );
        // The return type's line (the function is on line 2 after `<?php`).
        assert_eq!(e.line, 2);
    }

    #[test]
    fn parameter_errors_are_replicated() {
        // `void` as a parameter type slips past the parser's validation; the
        // builder's loop catches it (as the old compiler's did).
        let src = "<?php\nfunction f(void $x) {}\n";
        let (program, mut c) = replay(src);
        let rec = fn_record(b"f", b"f", None, false);
        let e = build_fn_host(
            &rec,
            &FnAst::Func(first_func(&program)),
            empty_table(),
            None,
            &mut c,
        )
        .expect_err("void param");
        assert!(
            e.message
                .contains("void cannot be used as a parameter type"),
            "{}",
            e.message
        );
        assert_eq!(e.line, 2);

        // A default the declared type does not admit.
        let src = "<?php\nfunction f(int $x = 's') {}\n";
        let (program, mut c) = replay(src);
        let rec = fn_record(b"f", b"f", None, false);
        let e = build_fn_host(
            &rec,
            &FnAst::Func(first_func(&program)),
            empty_table(),
            None,
            &mut c,
        )
        .expect_err("bad default");
        assert!(
            e.message
                .contains("Cannot use string as default value for parameter $x of type int"),
            "{}",
            e.message
        );

        // The rest (`$this`, auto-globals, duplicate names, variadic with a
        // default, promoted parameters, standalone void/never) the parser
        // rejects before any compiler sees them — the builder's copies are
        // defensive; the C-ops pass never hands it such a record.
    }
}
