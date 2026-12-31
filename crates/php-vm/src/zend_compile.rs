// Derived from php-src Zend/zend_compile.c. Similarity metric to original: 40%
//   Copyright © Zend Technologies Ltd., a subsidiary company of Perforce Software, Inc., and Contributors.
//   Authors: Andi Gutmans <andi@php.net>, Zeev Suraski <zeev@php.net>, Nikita Popov <nikic@php.net>
//   (Zend/zend_partial.h) Authors: Arnaud Le Blanc <arnaud.lb@gmail.com>
// Rust port: Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// SPDX-License-Identifier: BSD-3-Clause

//! The compiler's emission of C's ops (`zend_compile.c`), ported a family
//! at a time (ALIGNING_DATA.md, step 3): a script or function made only of
//! what is ported compiles to C's ops; anything else is [`Unsupported`],
//! and our own compiler keeps it until its family is ported.

use crate::zend_op::{ex_num_to_var, op, ZendOp, IS_CONST, IS_CV, IS_TMP_VAR, IS_UNUSED};
use php_parser::ast::{BinaryOp, Expr, ExprKind, IncDecOp, Stmt, StmtKind, VarName};
use php_runtime::{Value, ZStr};

thread_local! {
    /// Whether the compilation running is opcache's with its DFA pass and
    /// dead code elimination (passes 6 and 14 of `opcache.optimization_level`):
    /// [`ZendCompile::dce_unused_statics`].
    static DCE_STATICS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Whether the compilation running is opcache's with its call-graph DFA
    /// pass (passes 6 and 7): `zend_dfa_optimize_calls` marks the literal
    /// pre-bound arguments of a partial application (`const_args`).
    static PFA_CONST_ARGS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The line of the innermost statement the last compilation could not
    /// compile (0: none).
    static UNSUPPORTED_LINE: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// The line of this file that first refused the last compilation.
    static UNSUPPORTED_SITE: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// What that refusal was of, when it names it (a node's kind, a
    /// function's name).
    static UNSUPPORTED_WHAT: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

/// While alive, the compilations of this thread are opcache's with
/// dead code elimination when `on` ([`ZendCompile::dce_unused_statics`]).
#[derive(Debug)]
pub struct DceStatics(bool);

impl DceStatics {
    /// Sets the mode for the compilations until this is dropped.
    #[must_use]
    pub fn new(on: bool) -> Self {
        DceStatics(DCE_STATICS.with(|c| c.replace(on)))
    }
}

impl Drop for DceStatics {
    fn drop(&mut self) {
        DCE_STATICS.with(|c| c.set(self.0));
    }
}

/// While alive, the compilations of this thread are opcache's with its
/// call-graph DFA pass when `on` (the partial applications'
/// `const_args`, [`ZendCompile::compile_call_partial`]).
#[derive(Debug)]
pub struct CallGraphPass(bool);

impl CallGraphPass {
    /// Sets the mode for the compilations until this is dropped.
    #[must_use]
    pub fn new(on: bool) -> Self {
        CallGraphPass(PFA_CONST_ARGS.with(|c| c.replace(on)))
    }
}

impl Drop for CallGraphPass {
    fn drop(&mut self) {
        PFA_CONST_ARGS.with(|c| c.set(self.0));
    }
}

/// What the refusal of [`unsupported_site`] was of (empty: not named).
#[must_use]
pub fn unsupported_what() -> String {
    UNSUPPORTED_WHAT.with(|w| w.borrow().clone())
}

/// [`unsup`], naming what was refused: a node's kind (the first word of
/// its `Debug` form) or a name.
#[track_caller]
#[cold]
fn unsup_what(what: &str) -> CompileFail {
    if UNSUPPORTED_SITE.with(std::cell::Cell::get) == 0 {
        let w: String = what
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        UNSUPPORTED_WHAT.with(|s| *s.borrow_mut() = w);
    }
    let line = std::panic::Location::caller().line();
    UNSUPPORTED_SITE.with(|s| {
        if s.get() == 0 {
            s.set(line);
        }
    });
    CompileFail::Unsupported
}

/// The line of this file whose refusal ended the last compilation (0:
/// none): which construct was not ported, for `BUZZS_ZEND_OPS_WHY`.
#[must_use]
pub fn unsupported_site() -> u32 {
    UNSUPPORTED_SITE.with(std::cell::Cell::get)
}

/// [`CompileFail::Unsupported`], its site noted (the first refusal is the innermost).
#[track_caller]
#[cold]
fn unsup() -> CompileFail {
    let line = std::panic::Location::caller().line();
    UNSUPPORTED_SITE.with(|s| {
        if s.get() == 0 {
            s.set(line);
        }
    });
    CompileFail::Unsupported
}

/// A real PHP compile error reported directly by [`ZendCompile`] without
/// falling back to the legacy compiler.
#[cold]
fn cerr(msg: impl Into<String>, line: u32) -> CompileFail {
    CompileFail::Error(crate::compiler::CompileError {
        message: msg.into(),
        line,
        is_parse: false,
        warnings: Vec::new(),
    })
}

/// Notes an op of a compiled op array that has no handler yet (it runs on
/// the old ops): its opcode named as the refusal, its line the line, site
/// `u32::MAX`, unless a refusal is noted already.
pub(crate) fn note_unhandled_op(opcode: u8, line: u32) {
    if UNSUPPORTED_SITE.with(std::cell::Cell::get) != 0 {
        return;
    }
    UNSUPPORTED_SITE.with(|s| s.set(u32::MAX));
    UNSUPPORTED_LINE.with(|l| l.set(line));
    UNSUPPORTED_WHAT.with(|w| *w.borrow_mut() = format!("no handler op {opcode}"));
}

/// Clears the last refusal's line, site and name (before a compilation
/// whose refusal is to be named on its own, a method's).
pub fn reset_unsupported() {
    UNSUPPORTED_LINE.with(|l| l.set(0));
    UNSUPPORTED_SITE.with(|l| l.set(0));
    UNSUPPORTED_WHAT.with(|w| w.borrow_mut().clear());
}

/// The line of the innermost statement the last [`ZendCompile::compile_script`]
/// could not compile (0: none); the diagnostic of `BUZZS_ZEND_OPS_WHY`.
#[must_use]
pub fn unsupported_line() -> u32 {
    UNSUPPORTED_LINE.with(std::cell::Cell::get)
}

/// Result of compiling on C's ops: either a real PHP compile error or a
/// construct whose emission is not ported yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompileFail {
    /// A construct whose emission is not ported yet.
    Unsupported,
    /// A real PHP compile error, surfaced directly without fallback.
    Error(crate::compiler::CompileError),
}

/// `znode`: an operand as the compiler holds it before emission (a
/// constant is its value; `SET_NODE` makes it a literal).
#[derive(Debug, Clone)]
enum Znode {
    Unused,
    Const(Value),
    Tmp(u32),
    Var(u32),
    Cv(u32),
}

/// An op array being compiled (`CG(active_op_array)`): its ops, literals,
/// compiled variables' names and temporaries.
#[derive(Debug, Default)]
pub struct ZendCompile {
    /// The file's namespace and imports where this code is
    /// (`FC(current_namespace)`, `FC(imports)`, ...).
    pub ns: NsCtx,
    /// Whether this is the main script's code (not a function's).
    is_main: bool,
    /// Whether the script is `eval()`'d code (`ZEND_EVAL_CODE`, whose
    /// final return is null, a file's 1).
    pub is_eval: bool,
    /// The byte offset after the file's `__halt_compiler();`, when it has
    /// one: what `__COMPILER_HALT_OFFSET__` is in it.
    pub halt_offset: Option<i64>,
    /// `opcodes`.
    pub ops: Vec<ZendOp>,
    /// `literals`.
    pub literals: Vec<Value>,
    /// `vars`.
    pub vars: Vec<ZStr>,
    /// `T`.
    pub t: u32,
    /// `CG(zend_lineno)`.
    line: u32,
    /// `cache_size`: the run-time cache's size in bytes (until
    /// [`ZendCompile::place_kept_slots`], without the kept slots).
    pub cache_size: u32,
    /// The size in bytes of the kept slots allocated
    /// ([`ZendCompile::alloc_kept_slots`]).
    kept_size: u32,
    /// `num_args` (the declared parameters) of a function.
    pub num_args: u32,
    /// Each parameter's `ZEND_SEND_BY_REF` (`arg_info`'s pass by reference).
    pub ref_params: Vec<bool>,
    /// `required_num_args`.
    pub required_num_args: u32,
    /// `ZEND_ACC_VARIADIC`: the last parameter is variadic (`ref_params`
    /// has it last; `num_args` does not count it).
    pub variadic: bool,
    /// `ZEND_ACC_RETURN_REFERENCE` (a generator's refers to its yields).
    pub(crate) returns_ref: bool,
    /// The arguments just compiled may leave extra named ones (the next
    /// call op's `ZEND_FCALL_MAY_HAVE_EXTRA_NAMED_PARAMS`).
    extra_named_args: bool,
    /// `function_name` (empty for a script's main code).
    pub function_name: ZStr,
    /// The functions declared at the top level, bound at compile time
    /// (`CG(function_table)` as `zend_compile_func_decl` fills it for a
    /// top-level declaration): each one's lower-case name and op array.
    pub functions: Vec<(ZStr, ZendCompile)>,
    /// The lower-case names and parameter counts of every function the
    /// file declares at its top level (bound before its code runs, so a
    /// call that reaches one before its compilation is done is made by
    /// name: `fbc_is_finalized`). Shared with every child pass: the
    /// table is filled once, before a file's bodies compile, and read
    /// only — a `Vec` clone per body made a file of N top-level
    /// functions hold O(N²) of it (`map_ptr_last.phpt`'s 4096).
    pub(crate) declared: std::rc::Rc<Vec<(ZStr, u32)>>,
    /// The internal functions by lower-case name (`CG(function_table)`'s
    /// entries for them), for the calls bound at compile time.
    internal: Option<InternalLookup>,
    /// The user functions declared before this compile
    /// (`CG(function_table)`'s entries for them), for the calls bound at
    /// compile time: none where opcache compiles the file
    /// (`ZEND_COMPILE_IGNORE_OTHER_FILES`).
    pub user_fns: Option<UserLookup>,
    /// The constants substituted at compile time (`zend_try_ct_eval_const`).
    ct_constants: Option<crate::compiler::CtConstants>,
    /// The next call compiles for `BP_VAR_FUNC_ARG` (an argument of an
    /// unknown callee): its result stays a `VAR`.
    func_arg: bool,
    /// With [`Self::func_arg`]: the call is an argument sent to a callee
    /// unknown at compile time (`BP_VAR_FUNC_ARG` proper), not compiled for
    /// writing (`BP_VAR_W`), so it may take a frameless form.
    send_arg: bool,
    /// Whether a class of this lower-case name is declared (bound early,
    /// at compile time, as `zend_try_early_bind` binds a top-level class:
    /// its statement then compiles to nothing).
    declared_class: Option<ClassLookup>,
    /// `ZEND_ACC_HAS_RETURN_TYPE`: the declared return type's
    /// `ZEND_TYPE_PURE_MASK`, and whether it names a class.
    return_type: Option<RetType>,
    /// `ZEND_ACC_HAS_TYPE_HINTS`: any parameter has a type (a return
    /// type alone does not set it, `zend_compile_params`).
    param_type_hints: bool,
    /// Compiling a method that is not static (`this_guaranteed_exists`):
    /// `$this` is the frame's object (an unused `op1` for `$this->...`).
    this_ok: bool,
    /// Compiling a closure's body: its scope is not known at compile time
    /// (`zend_is_scope_known`), as the closure may be rebound.
    pub(crate) in_closure: bool,
    /// `CG(context).active_property_info_name`: the property whose hook
    /// (or default value, or attributes) is being compiled, for
    /// `__PROPERTY__`. A closure in a hook has none
    /// (`zend_oparray_context_begin`).
    prop_name: Option<ZStr>,
    /// The op ranges compiled as constant expressions (`zend_ast_evaluate`'s
    /// rules: [`crate::zend_execute::build_op_array`] gives their property
    /// and dimension reads, unpacks and `::class` fetches those rules).
    pub const_expr_ranges: Vec<(u32, u32)>,
    /// `__FUNCTION__` in a constant expression: the name of the op array it
    /// is compiled in (`CG(active_op_array)`; the expression's own op array
    /// stays nameless, which marks its frame).
    function_const: Option<ZStr>,
    /// `__METHOD__` in a constant expression: what C's
    /// `zend_try_ct_eval_magic_const` gives for the op array and class the
    /// expression is compiled in.
    method_const: Option<ZStr>,
    /// The class expression compiled next is that of a static property or
    /// a static call: an inner part of a short-circuiting chain
    /// (`zend_short_circuiting_mark_inner(class_ast)`).
    class_ref_inner: bool,
    /// `ZEND_CONST_OBJECT_FETCH` (`zend_mark_const_object_fetch`): the
    /// address of the constant or class constant that is the object of the
    /// property fetch being compiled for writing (`OBJ->p = v`), 0 for
    /// none.
    const_object: usize,
    /// The next expression memoized is a call compiled as a variable
    /// (`zend_compile_var_inner` under `CG(memoize_mode)`:
    /// `zend_compile_memoized_expr(result, ast, BP_VAR_W)`).
    memoize_w: bool,
    /// Compiling a trait's method (or a closure in one): `self` is the
    /// class using the trait, not known at compile time
    /// (`zend_is_scope_known`); `__CLASS__` is found at run time.
    pub in_trait: bool,
    /// `ZEND_ACC_STRICT_TYPES` of the file (`declare(strict_types=1)`).
    pub strict_types: bool,
    /// `EG(assertions)` at compile time (`zend.assertions`; below 0,
    /// `assert()` compiles to `true`). (`None`: not known, `assert()` left
    /// to the old ops.)
    pub assertions: Option<i64>,
    /// The compiled operands standing in expressions
    /// ([`Self::znode_expr`]), each taken once.
    znodes: Vec<Option<Znode>>,
    /// A constant expression is being compiled
    /// ([`Self::compile_const_expr`]): what C evaluates from the AST
    /// (`zend_ast_evaluate`) with rules of its own is marked for the
    /// executor ([`CONST_EXPR_FCC`]).
    const_expr: bool,
    /// [`Self::compile_assert`]'s call of `assert()` under way.
    in_assert: bool,
    /// The call about to be compiled is a first-class callable's
    /// (`f(...)`, `ZEND_AST_CALLABLE_CONVERT`): the function itself, with
    /// no special compile ([`Self::compile_callable_convert`]).
    fcc: bool,
    /// The call about to be compiled is compiled for `BP_VAR_FUNC_ARG` or
    /// `BP_VAR_W`, not read: its result is a `VAR`.
    call_fa: bool,
    /// With [`Self::call_fa`]: for `BP_VAR_FUNC_ARG` (an argument of an
    /// unknown callee), where a frameless form is still taken; for writing
    /// (`$x = &min(...)`) it is not.
    call_send: bool,
    /// `CG(context).in_jmp_frameless_branch`: the arguments of a call with a
    /// `ZEND_JMP_FRAMELESS` branch are being compiled (no branch nests).
    in_jmp_frameless_branch: bool,
    /// `CG(context).has_assigned_to_http_response_header`: once this op
    /// array writes `$http_response_header` (or takes it as a parameter),
    /// later reads of `$http_response_header` do not raise the deprecation.
    http_response_header_assigned: bool,
    /// The compiled variables by name ([`ZendCompile::lookup_cv`]).
    var_index: rustc_hash::FxHashMap<Vec<u8>, u32>,
    /// `ZEND_ACC_GENERATOR`: its `RETURN`s become `ZEND_GENERATOR_RETURN`
    /// (`pass_two`).
    pub is_generator: bool,
    /// Locals whose value is known wherever an interpolation reads them
    /// ([`folded_locals`]): such a read compiles to the string itself.
    folded: Vec<(Box<[u8]>, Vec<u8>)>,
    /// The fetch type of the `new self`/`parent`/`static` being compiled.
    new_fetch_type: u32,
    /// The `ZEND_FETCH_CLASS` result of the `new $class` being compiled.
    new_class_var: Option<u32>,
    /// `CG(memoize_mode)`: 0 none, [`MEMOIZE_COMPILE`] or
    /// [`MEMOIZE_FETCH`] (`??=` compiles its target twice).
    memoize_mode: u8,
    /// `ZEND_ACC_DEPRECATED` or `ZEND_ACC_NODISCARD`: the function has
    /// `#[\Deprecated]` or `#[\NoDiscard]`, so a call of it is made by
    /// `ZEND_DO_FCALL_BY_NAME`, which raises the notice
    /// (`zend_get_call_op`).
    pub call_notice: bool,
    /// `ZEND_ACC_DEPRECATED` alone (`#[\Deprecated]`, not `#[\NoDiscard]`):
    /// `zend_try_inline_call` never inlines a call of it — the notice stands
    /// even when the result is used (its `no_discard` only drops
    /// `ZEND_ACC_NODISCARD`).
    pub deprecated: bool,
    /// `FC(declarables).ticks`: N of the `declare(ticks=N)` in effect (0:
    /// none); a `ZEND_TICKS` follows each statement compiled under it.
    pub ticks: u32,
    /// How many attributes the `const` statements compiled so far have:
    /// the offset of the next attributed statement's, the `extended_value`
    /// of its `ZEND_DECLARE_ATTRIBUTED_CONST` (C: the size of the main
    /// `op_array`'s attributes table, which holds the attributes of every
    /// constant of the file; `DeclTable::const_attributes_at`).
    pub const_attrs: u32,
    /// `CG(short_circuiting_opnums)`: the `ZEND_JMP_NULL`s of the nullsafe
    /// chain being compiled, their target and result set when its
    /// outermost node is done (`zend_short_circuiting_commit`).
    sc_jumps: Vec<usize>,
    /// `ZEND_SHORT_CIRCUITING_INNER` for the expression compiled next: an
    /// inner part of a chain, which its outermost node commits.
    sc_inner: bool,
    /// The `ZEND_AST_ASSIGN_REF` compiled next is a statement's
    /// (`zend_compile_assign_ref(NULL, ast, BP_VAR_R)`): its result is not
    /// read, so it is not dereferenced into a TMP.
    assign_ref_stmt: bool,
    /// `CG(memoized_exprs)`: each expression compiled under
    /// [`MEMOIZE_COMPILE`] and its node (a copy of a temporary).
    memoized: Vec<(*const Expr, Znode)>,
    /// The lower-case name of the class whose method is compiled.
    pub class_lc: Option<Vec<u8>>,
    /// Its name as declared (`__CLASS__`, `__METHOD__`).
    pub class_name: Option<ZStr>,
    /// The class's methods declared so far, the one being compiled the last
    /// (`CG(active_class_entry)->function_table`, which
    /// `zend_begin_method_decl` adds each to before its body).
    pub class_methods: ClassMethods,
    /// The class's constants declared so far (`constants_table`).
    pub class_consts: ClassConsts,
    /// `static_variables`: each `static` variable's initial value (null
    /// for one initialised at run time), by its bucket's position.
    pub static_variables: Vec<Value>,
    /// Whether a user class's method has its body on C's ops (lower-case
    /// class, lower-case method): a static call to it is bound at compile
    /// time (`ZEND_DO_UCALL`).
    pub method_on_zend: Option<MethodLookup>,
    /// The constants substituted for `X::C` of an internal class.
    pub class_const: Option<ClassConstLookup>,
    /// The class statements (lower-case name, line) the old unit bound early
    /// (`Some`): they compile to nothing.
    pub early_bound: Option<ClassDeclLookup>,
    /// The index in the old unit's declaration table of the class declared
    /// by a statement (lower-case name, line): what `ZEND_DECLARE_CLASS`
    /// binds.
    class_decl: Option<ClassDeclLookup>,
    /// The closures' declarations (`ZEND_DECLARE_LAMBDA_FUNCTION`).
    pub closure_decl: Option<ClosureDeclLookup>,
    /// The index in the old unit's declaration table of a function
    /// declared inside a block or a function (lower-case name, line): what
    /// `ZEND_DECLARE_FUNCTION` binds.
    pub func_decl: Option<ClassDeclLookup>,
    /// The anonymous classes' declarations (`ZEND_DECLARE_ANON_CLASS`).
    pub anon_class: Option<AnonClassLookup>,
    /// `CG(compiled_filename)`, for `__FILE__` and `__DIR__`.
    filename: Option<ZStr>,
    /// `try_catch_array`.
    pub try_catch: Vec<TryCatch>,
    /// `CG(context).try_catch_offset`: the `try` being compiled.
    current_try_catch: Option<u32>,
    /// `CG(context).brk_cont_array`.
    brk_cont: Vec<BrkCont>,
    /// `CG(context).current_brk_cont` (`None`: `-1`, no loop).
    current_brk_cont: Option<usize>,
    /// `CG(loop_var_stack)`.
    loop_vars: Vec<LoopVar>,
    /// `CG(context).labels`: each `goto` label's name, the loop it is in
    /// (`brk_cont`) and its op (`opline_num`).
    labels: Vec<(Vec<u8>, Option<usize>, u32)>,
    /// `FC(function_table)` of the declarations this pass sees, recorded
    /// as it compiles (issue #61's single-compile pass): what the unit's
    /// [`crate::opcode::DeclTable`] is built from once the second walk is
    /// gone. A child pass (function/method/closure body) records into its
    /// own and the parent merges the child's records in when the child
    /// finishes — the same shape as the old compiler's per-op-array tables
    /// pushed to the unit table.
    record: DeclRecorder,
    /// The request-wide anonymous-class counter's value when this pass
    /// started (`Vm::anon_counter`; a child pass inherits its parent's
    /// current value), and the value the next generated name takes. The
    /// old compiler's `FC(declarables).anon_counter`: a class expression
    /// takes its number from here, pre-incremented
    /// (`{n}@anonymous\0{file}:{line}${x}`, compiler/decl.rs), and the
    /// final value is written back to the VM when the file ends
    /// (`UnitMeta.anon_end`).
    pub(crate) anon_base: u32,
    pub(crate) anon_next: u32,
    /// Standalone declaration-index bases (issue #61 stage 4): when the
    /// pass runs without pre-existing old-unit lookups (`closure_decl`,
    /// `func_decl`, `class_decl` are `None`), each emitted `DECLARE_*` op's
    /// index is `base + self.record.{functions,classes}.len()`, which equals
    /// the record's final unit-table position after all child merges.
    pub(crate) fn_idx_base: usize,
    pub(crate) class_idx_base: usize,
    /// Explicit closure name override for a top-level lambda (e.g.
    /// `compile_pfa_closure`'s `{closure:fn}`), cleared in child scopes.
    pub(crate) closure_name_override: Option<ZStr>,
    /// Owner display name (`foo()`, `C::m()`) when compiling a function or
    /// method's attribute arguments (`{closure:owner:line}`).
    pub(crate) attr_owner: Option<String>,
    /// `zend_check_stack_limit()` model (`opts.stack_limit`), when active.
    pub(crate) stack_limit: Option<crate::compiler::CompileStackLimit>,
    /// `ZEND_COMPILE_NO_BUILTINS` (`opts.no_builtins`): no call compiles to
    /// a special function's opcode (`zend_try_compile_special_func`).
    pub(crate) no_builtins: bool,
    /// `EG(precision)` while compiling (`opts.precision`): the text of a
    /// float constant converted to a string. `None` when not known (a
    /// constant expression compiled for later evaluation), such
    /// conversions then left to run time.
    pub(crate) precision: Option<i64>,
}

/// `zend_try_catch_element`: a `try` block's ops and handlers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TryCatch {
    /// `try_op`.
    pub try_op: u32,
    /// `catch_op` (0: none).
    pub catch_op: u32,
    /// `finally_op` (0: none).
    pub finally_op: u32,
    /// `finally_end` (0: none).
    pub finally_end: u32,
}

/// `ZEND_LAST_CATCH`: `ZEND_CATCH`'s flag for the last class of the last
/// `catch`.
pub const ZEND_LAST_CATCH: u32 = 1;

/// `zend_brk_cont_element`: a loop's or `switch`'s targets.
#[derive(Debug, Clone, Copy)]
struct BrkCont {
    /// `start`: the op the loop's variable is live from, `-1` for a loop
    /// without one (nothing to free on leaving it).
    start: i32,
    cont: u32,
    brk: u32,
    parent: Option<usize>,
}

/// `zend_loop_var`: what leaving a loop early frees (`ZEND_FE_FREE` of a
/// `foreach`'s array, `ZEND_FREE` of a `switch`'s subject; `ZEND_NOP`:
/// nothing).
#[derive(Debug, Clone, Copy)]
struct LoopVar {
    opcode: u8,
    var_type: u8,
    var_num: u32,
    /// A `ZEND_FAST_CALL`'s `try` element.
    try_catch_offset: u32,
}

/// A declared return type as the compiler tests it.
#[derive(Debug, Clone, Copy)]
struct RetType {
    /// `MAY_BE_*` bits of its builtin types.
    mask: u32,
    /// `void`.
    void: bool,
    /// `never`.
    never: bool,
    /// `mixed`.
    mixed: bool,
}

/// `zend_compile_typename`'s mask of an AST type: `None` for what is not
/// ported yet (`static`, an intersection).
fn ret_type_of(t: &php_parser::ast::Type) -> Option<RetType> {
    use php_parser::ast::TypeKind;
    let mut r = RetType {
        mask: 0,
        void: false,
        never: false,
        mixed: false,
    };
    fn add(t: &php_parser::ast::Type, r: &mut RetType) -> Option<()> {
        use php_runtime::ty;
        match &t.kind {
            TypeKind::Array => r.mask |= 1 << ty::ARRAY,
            TypeKind::Callable => r.mask |= 1 << 12,
            TypeKind::Nullable(inner) => {
                r.mask |= 1 << ty::NULL;
                add(inner, r)?;
            }
            TypeKind::Union(ts) => {
                for x in ts {
                    add(x, r)?;
                }
            }
            // `static` and an intersection (a DNF type's part): class
            // types, no bit here; the run-time check has the whole type.
            TypeKind::Static | TypeKind::Intersection(_) => {}
            TypeKind::Named(n) => {
                let lc = n.name.to_ascii_lowercase();
                if n.kind != php_parser::ast::NameKind::Unqualified {
                    // A class: no bit.
                    return Some(());
                }
                match lc.as_slice() {
                    b"int" => r.mask |= 1 << ty::LONG,
                    b"float" => r.mask |= 1 << ty::DOUBLE,
                    b"string" => r.mask |= 1 << ty::STRING,
                    b"bool" => r.mask |= (1 << ty::FALSE) | (1 << ty::TRUE),
                    b"false" => r.mask |= 1 << ty::FALSE,
                    b"true" => r.mask |= 1 << ty::TRUE,
                    b"null" => r.mask |= 1 << ty::NULL,
                    b"object" => r.mask |= 1 << ty::OBJECT,
                    b"iterable" => r.mask |= 1 << ty::ARRAY,
                    b"void" => r.void = true,
                    b"never" => r.never = true,
                    b"mixed" => {
                        r.mixed = true;
                        r.mask |= 0x3fe;
                    }
                    // `self`, `parent`, a class.
                    _ => {}
                }
            }
        }
        Some(())
    }
    add(t, &mut r)?;
    Some(r)
}

/// Whether a parameter's type names a class: `self` and `parent` depend on
/// the function's scope and are left out.
fn names_a_class(t: &php_parser::ast::Type) -> bool {
    use php_parser::ast::{NameKind, TypeKind};
    match &t.kind {
        TypeKind::Array | TypeKind::Callable | TypeKind::Static => false,
        TypeKind::Nullable(inner) => names_a_class(inner),
        TypeKind::Union(ts) | TypeKind::Intersection(ts) => ts.iter().any(names_a_class),
        TypeKind::Named(n) => {
            let lc = n.name.to_ascii_lowercase();
            n.kind != NameKind::Unqualified
                || !(crate::compiler::decl::is_builtin_type(&lc)
                    || matches!(lc.as_slice(), b"self" | b"parent"))
        }
    }
}

/// `ZEND_GOTO`: `goto`'s compile-time jump, resolved to `ZEND_JMP` by
/// `pass_two` (`zend_resolve_goto_label`).
const ZEND_GOTO: u8 = 253;
/// `ZEND_BRK`, `ZEND_CONT`: the compile-time jumps of `break` and
/// `continue`, resolved to `ZEND_JMP` by `pass_two`.
const ZEND_BRK: u8 = 254;
/// See [`ZEND_BRK`].
const ZEND_CONT: u8 = 255;
/// `ZEND_FREE_ON_RETURN`.
const ZEND_FREE_ON_RETURN: u32 = 1;

/// The lookup of an internal function by its lower-case name.
#[derive(Clone)]
pub struct InternalLookup(pub std::rc::Rc<dyn Fn(&[u8]) -> Option<Internal>>);

impl std::fmt::Debug for InternalLookup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("InternalLookup")
    }
}

/// A user function `CG(function_table)` holds when a compile starts,
/// finalized (`fbc_is_finalized`) on C's ops: the `fbc` of a call by name
/// to a function code run before declared (`zend_compile_call`).
#[derive(Debug, Clone)]
pub struct KnownUser {
    /// `num_args`: the parameters before a variadic one.
    pub num_args: u32,
    /// `last_var` and `T`, for `zend_vm_calc_used_stack`.
    pub last_var: u32,
    /// See [`KnownUser::last_var`].
    pub t: u32,
    /// Each parameter taken by reference, a variadic one last.
    pub ref_params: Vec<bool>,
    /// `ZEND_ACC_VARIADIC`.
    pub variadic: bool,
    /// `ZEND_ACC_DEPRECATED` or `ZEND_ACC_NODISCARD`: called by
    /// `ZEND_DO_FCALL_BY_NAME` (`zend_get_call_op`).
    pub call_notice: bool,
    /// The parameters' names (`arg_info[i].name`).
    pub names: Vec<ZStr>,
}

/// The lookup of a [`KnownUser`] by lower-case name: nothing for a
/// function `zend_compile_ignore_function` hides.
#[derive(Clone)]
pub struct UserLookup(pub std::rc::Rc<UserLookupFn>);

/// See [`UserLookup`].
pub type UserLookupFn = dyn Fn(&[u8]) -> Option<KnownUser>;

impl std::fmt::Debug for UserLookup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("UserLookup")
    }
}

/// The lookup of a declared class by lower-case name: [`CLASS_NONE`],
/// [`CLASS_INTERNAL`] or [`CLASS_USER`].
#[derive(Clone)]
pub struct ClassLookup(pub std::rc::Rc<dyn Fn(&[u8]) -> u8>);

/// Not declared (at compile time).
pub const CLASS_NONE: u8 = 0;
/// An internal class.
pub const CLASS_INTERNAL: u8 = 1;
/// A user class (bound early).
pub const CLASS_USER: u8 = 2;

/// `zend_compile_static_call`'s "Check if we already know which method
/// we're calling" for a class named by a literal: the method
/// `zend_get_compatible_func_or_null` finds in the class
/// `CG(class_table)` holds under that name when the call compiles
/// (lower-case class name, lower-case method name, the call's byte offset
/// in the file), `None` when there is none.
#[derive(Clone)]
#[allow(clippy::type_complexity)]
pub struct MethodLookup(pub std::rc::Rc<dyn Fn(&[u8], &[u8], u32) -> Option<KnownMethod>>);

/// A method bound at compile time ([`MethodLookup`]): each parameter's pass
/// by reference, whether the last is variadic, whether the method is
/// internal (`ZEND_DO_FCALL`: `zend_get_call_op` gives `ZEND_DO_ICALL` only
/// after `ZEND_INIT_FCALL`) rather than a user one (`ZEND_DO_UCALL`), and
/// the parameters' names (`arg_info[i].name`, for named arguments).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KnownMethod {
    pub by_ref: Vec<bool>,
    pub variadic: bool,
    pub internal: bool,
    pub names: Vec<ZStr>,
}

/// The methods of the classes declared before a file compiles, as
/// [`MethodLookup`] binds them (lower-case class and method names): the
/// class's `function_table` entry, its own method or an inherited one.
#[derive(Clone)]
#[allow(clippy::type_complexity)]
pub struct OtherClassMethods(pub std::rc::Rc<dyn Fn(&[u8], &[u8]) -> Option<KnownMethod>>);

impl std::fmt::Debug for OtherClassMethods {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OtherClassMethods")
    }
}

/// The method a call from outside its class binds to at compile time
/// (`zend_get_compatible_func_or_null`): a public one; none that is
/// `#[\Deprecated]` or `#[\NoDiscard]` (`ZEND_DO_FCALL_BY_NAME`, left to
/// run time here), nor an internal one with a `@prefer-ref` parameter.
#[must_use]
pub fn known_method(m: &crate::func::Method) -> Option<KnownMethod> {
    use crate::func::flags;
    if (m.flags | m.func.flags()) & (flags::DEPRECATED | flags::NODISCARD) != 0 {
        return None;
    }
    public_method(m)
}

/// `ce->constructor` as `zend_compile_new` binds it in a class declared
/// before the compile: for a class whose `get_constructor` is
/// `zend_std_get_constructor`, one `is_func_accessible` from outside the
/// class (a public one), `#[\Deprecated]` or `#[\NoDiscard]` too
/// (`zend_get_call_op` keeps `ZEND_DO_FCALL` after `ZEND_NEW`).
#[must_use]
pub fn known_ctor(cls: &crate::class::Class) -> Option<KnownMethod> {
    if cls
        .hooks
        .as_ref()
        .is_some_and(|h| h.get_constructor.is_some())
    {
        return None;
    }
    public_method(cls.find_method(b"__construct")?)
}

/// A public method as a call binds it, unless it is an internal one with a
/// `@prefer-ref` parameter.
fn public_method(m: &crate::func::Method) -> Option<KnownMethod> {
    use crate::func::flags;
    let fl = m.flags | m.func.flags();
    if m.flags & flags::VISIBILITY != flags::PUBLIC {
        return None;
    }
    let internal = matches!(m.func, crate::func::Func::Builtin(_));
    let params = m.func.params();
    if internal
        && params
            .iter()
            .any(|p| p.promote & crate::opcode::PREFER_REF != 0)
    {
        return None;
    }
    Some(KnownMethod {
        by_ref: params.iter().map(|p| p.by_ref).collect(),
        variadic: fl & flags::VARIADIC != 0 || params.last().is_some_and(|p| p.variadic),
        internal,
        names: params.iter().map(|p| p.name.clone()).collect(),
    })
}

/// A top-level class of a file as a static call compiled after it finds
/// it ([`ct_bound_classes`]).
#[derive(Clone, Debug)]
pub(crate) struct CtClass {
    /// Lower-case name, in its namespace.
    pub lc: Vec<u8>,
    /// Where its declaration ends: a call after it compiles once the class
    /// is in `CG(class_table)`.
    pub end: u32,
    /// The parent's lower-case name.
    pub parent: Option<Vec<u8>>,
    /// Whether `zend_compile_class_decl` binds it at compile time.
    pub bound: bool,
    /// Its methods: lower-case name, and the method a call binds to (`None`
    /// for one `zend_get_compatible_func_or_null` leaves unbound from
    /// outside the class: not public; or a call this compiler leaves
    /// unbound: `#[\Deprecated]` or `#[\NoDiscard]`, `ZEND_DO_FCALL_BY_NAME`
    /// in `zend_get_call_op`).
    pub methods: Vec<(Vec<u8>, Option<KnownMethod>)>,
}

/// The file's top-level classes in declaration order, each with whether
/// `zend_compile_class_decl` (`toplevel`) binds it at compile time: not an
/// enum (its interfaces are added as it compiles), no interface, no trait,
/// no property `set` hook whose variance may wait on a class (approximated
/// as a `set` hook declaring its parameter's type:
/// `num_hooked_prop_variance_checks`), a name no class has yet, and no
/// parent or one the class table holds (`zend_try_early_bind` assumed to
/// succeed). `table` is the class table as the compile starts
/// ([`ClassLookup`]: [`CLASS_USER`] a class of this file bound before).
pub(crate) fn ct_bound_classes<'a>(
    classes: impl IntoIterator<Item = (&'a php_parser::ast::ClassDecl, &'a NsCtx)>,
    table: Option<&ClassLookup>,
) -> Vec<CtClass> {
    use php_parser::ast::{ClassKind, ClassMemberKind, Modifiers};
    let kind_of = |lc: &[u8]| table.map_or(CLASS_NONE, |f| (f.0)(lc));
    let mut out: Vec<CtClass> = Vec::new();
    for (d, ns) in classes {
        let Some(name) = &d.name else {
            continue;
        };
        // (Lower-cased in place: a name can be megabytes long, bug43128.phpt.)
        let mut lc = ns.prefix_with_ns(&name.name);
        lc.make_ascii_lowercase();
        let parent = d.extends.as_ref().map(|p| {
            let r = ns.resolve_class_name(p);
            r.strip_prefix(b"\\").unwrap_or(&r).to_ascii_lowercase()
        });
        let set_hook_typed = |hooks: &[php_parser::ast::PropertyHook]| {
            hooks.iter().any(|h| {
                h.name.name.eq_ignore_ascii_case(b"set")
                    && h.params
                        .as_ref()
                        .is_some_and(|ps| ps.iter().any(|p| p.ty.is_some()))
            })
        };
        let mut eligible = d.kind != ClassKind::Enum && d.implements.is_empty();
        let mut methods = Vec::new();
        for m in &d.members {
            match &m.kind {
                ClassMemberKind::TraitUse(_) => eligible = false,
                ClassMemberKind::Property(pg) => {
                    if pg
                        .props
                        .iter()
                        .any(|p| p.hooks.as_deref().is_some_and(set_hook_typed))
                    {
                        eligible = false;
                    }
                }
                ClassMemberKind::Method(md) => {
                    if md
                        .params
                        .iter()
                        .any(|p| p.hooks.as_deref().is_some_and(set_hook_typed))
                    {
                        eligible = false;
                    }
                    let public = !md
                        .modifiers
                        .intersects(Modifiers::PRIVATE | Modifiers::PROTECTED);
                    // (A constructor binds for `new` whatever its
                    // attributes: [`known_ctor`].)
                    let lc = md.name.name.to_ascii_lowercase();
                    let notice = lc != b"__construct" && attrs_have_call_notice(ns, &md.attributes);
                    methods.push((
                        lc,
                        (public && !notice).then(|| KnownMethod {
                            by_ref: md.params.iter().map(|p| p.by_ref).collect(),
                            variadic: md.params.last().is_some_and(|p| p.variadic),
                            internal: false,
                            names: param_names(&md.params),
                        }),
                    ));
                }
                _ => {}
            }
        }
        let held = |n: &[u8], out: &[CtClass]| {
            out.iter().any(|c| c.bound && c.lc == n)
                || matches!(kind_of(n), k if k == CLASS_INTERNAL || k == CLASS_USER + 1)
        };
        let bound = eligible && !held(&lc, &out) && parent.as_deref().is_none_or(|p| held(p, &out));
        out.push(CtClass {
            lc,
            end: d.span.end,
            parent,
            bound,
            methods,
        });
    }
    out
}

/// The [`MethodLookup`] of a file: a call to a method of one of its
/// top-level classes the declaration bound before the call (`classes`,
/// [`ct_bound_classes`]), the methods it inherits from a class outside the
/// file, and a method of a class already declared elsewhere (`others`:
/// lower-case class and method names, `zend_hash_find_ptr` of the class's
/// `function_table`, the method's own and inherited ones).
pub(crate) fn static_method_lookup(
    classes: std::rc::Rc<[CtClass]>,
    others: Option<OtherClassMethods>,
) -> MethodLookup {
    MethodLookup(std::rc::Rc::new(move |c: &[u8], m: &[u8], pos: u32| {
        let mut cur = c.to_vec();
        let mut first = true;
        loop {
            match classes.iter().find(|k| k.bound && k.lc == cur) {
                // (Declared after the call: not in the table yet, nor can
                // a class of its name be, or this one would not bind.)
                Some(k) if first && k.end > pos => return None,
                Some(k) => {
                    if let Some((_, known)) = k.methods.iter().find(|(lc, _)| lc == m) {
                        return known.clone();
                    }
                    cur = k.parent.clone()?;
                    first = false;
                }
                None => return others.as_ref().and_then(|f| (f.0)(&cur, m)),
            }
        }
    }))
}

/// Whether `attrs` hold `#[\Deprecated]` or `#[\NoDiscard]`, their names
/// resolved in `ns`.
pub(crate) fn attrs_have_call_notice(ns: &NsCtx, attrs: &php_parser::ast::Attributes) -> bool {
    attrs.iter().flat_map(|g| &g.attributes).any(|a| {
        let n = ns.resolve_class_name(&a.name);
        let n = n.strip_prefix(b"\\").unwrap_or(&n);
        n.eq_ignore_ascii_case(b"deprecated") || n.eq_ignore_ascii_case(b"nodiscard")
    })
}

impl std::fmt::Debug for MethodLookup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MethodLookup")
    }
}

/// The value a fetch of another class's constant is substituted by
/// (`zend_try_ct_eval_class_const` of a class in `CG(class_table)`): the
/// lower-case class name, the constant's name, and the fetch's first source
/// byte (a class of the file is in the table once its declaration has
/// compiled).
#[derive(Clone)]
pub struct ClassConstLookup(pub std::rc::Rc<ClassConstFn>);

/// The function of a [`ClassConstLookup`].
pub type ClassConstFn = dyn Fn(&[u8], &[u8], u32) -> Option<Value>;

/// The constants of the file's classes as each class is compiled, keyed by
/// the last source byte of its declaration ([`CtClass::end`]): each
/// constant's name and the value a fetch from another class is substituted
/// by (`None` where none is: not public, deprecated, or not a value
/// [`crate::compiler::ct_eval::substitutable`] takes).
pub(crate) type FileClassConsts =
    std::rc::Rc<std::cell::RefCell<rustc_hash::FxHashMap<u32, Vec<(Vec<u8>, Option<Value>)>>>>;

/// The [`ClassConstLookup`] of a file: a constant of one of its top-level
/// classes the declaration bound before the fetch (`classes`,
/// [`ct_bound_classes`]; its own, else one it inherits), else of a class in
/// the table as the compile started (`table`).
pub(crate) fn file_class_const_lookup(
    classes: std::rc::Rc<[CtClass]>,
    consts: FileClassConsts,
    table: Option<ClassConstLookup>,
) -> ClassConstLookup {
    ClassConstLookup(std::rc::Rc::new(move |c: &[u8], name: &[u8], pos: u32| {
        let mut cur = c.to_vec();
        let mut first = true;
        loop {
            match classes.iter().find(|k| k.bound && k.lc == cur) {
                // (Declared after the fetch: not in the table yet, nor can
                // a class of its name be, or this one would not bind.)
                Some(k) if first && k.end > pos => return None,
                Some(k) => {
                    if let Some((_, v)) = consts
                        .borrow()
                        .get(&k.end)
                        .and_then(|cs| cs.iter().find(|(n, _)| n == name))
                    {
                        return v.clone();
                    }
                    cur = k.parent.clone()?;
                    first = false;
                }
                None => return table.as_ref().and_then(|f| (f.0)(&cur, name, pos)),
            }
        }
    }))
}

/// `zend_is_valid_default_value` of an integer constant: a type naming
/// `float` but not `int` (nor `mixed`) makes it a float.
pub(crate) fn type_makes_int_float(ty: &php_parser::ast::Type) -> bool {
    fn names(t: &php_parser::ast::Type, f: &mut impl FnMut(&[u8])) {
        use php_parser::ast::TypeKind;
        match &t.kind {
            TypeKind::Named(n) if n.kind == php_parser::ast::NameKind::Unqualified => f(&n.name),
            TypeKind::Nullable(t) => names(t, f),
            TypeKind::Union(ts) | TypeKind::Intersection(ts) => {
                for t in ts {
                    names(t, f);
                }
            }
            _ => {}
        }
    }
    let (mut float, mut int) = (false, false);
    names(ty, &mut |n| {
        if n.eq_ignore_ascii_case(b"float") {
            float = true;
        } else if n.eq_ignore_ascii_case(b"int") || n.eq_ignore_ascii_case(b"mixed") {
            int = true;
        }
    });
    float && !int
}

impl std::fmt::Debug for ClassConstLookup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ClassConstLookup")
    }
}

impl std::fmt::Debug for ClassLookup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ClassLookup")
    }
}

/// The lookup of a class declaration in the old unit by lower-case name and
/// line.
#[derive(Clone)]
pub struct ClassDeclLookup(pub std::rc::Rc<dyn Fn(&[u8], u32) -> Option<u32>>);

impl std::fmt::Debug for ClassDeclLookup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ClassDeclLookup")
    }
}

/// The old unit's anonymous class starting at a byte: its generated name
/// and its parent's name in lower case (`ZEND_DECLARE_ANON_CLASS`'s
/// literals).
#[derive(Clone)]
#[allow(clippy::type_complexity)]
pub struct AnonClassLookup(pub std::rc::Rc<dyn Fn(u32) -> Option<(Vec<u8>, Option<Vec<u8>>)>>);

impl std::fmt::Debug for AnonClassLookup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AnonClassLookup")
    }
}

/// A method of the class being compiled, as a call `$this->m()` binds it
/// (`zend_compile_method_call`'s known `fbc`).
#[derive(Debug, Clone)]
pub struct ClassMethod {
    /// Its lower-case name.
    pub lc: Vec<u8>,
    /// `ZEND_ACC_PRIVATE` or `ZEND_ACC_FINAL`: the method a call on `$this`
    /// runs is this one.
    pub bound: bool,
    /// Each parameter taken by reference, and whether the last is variadic.
    pub ref_params: (Vec<bool>, bool),
    /// Its parameters' names (`arg_info[i].name`, for named arguments).
    pub names: Vec<ZStr>,
    /// Its body is on C's ops (`ZEND_DO_UCALL` can run it); one on the old
    /// ops is called by `ZEND_DO_FCALL`.
    pub on_zend: bool,
}

/// The names of declared parameters, without the `$`.
#[must_use]
pub fn param_names(params: &[php_parser::ast::Param]) -> Vec<ZStr> {
    params
        .iter()
        .map(|p| ZStr::from(&p.name.name[..]))
        .collect()
}

/// [`ZendCompile::class_methods`]: shared by the class's method compiles.
pub type ClassMethods = std::rc::Rc<std::cell::RefCell<Vec<ClassMethod>>>;

/// A constant the class being compiled has declared so far, as
/// `zend_try_ct_eval_class_const` finds it in
/// `CG(active_class_entry)->constants_table`.
#[derive(Debug, Clone)]
pub struct ClassConstCt {
    /// Its name.
    pub name: Vec<u8>,
    /// Its value, when `zend_eval_const_expr` folded its expression to one
    /// a fetch is substituted by (a scalar or a constant array).
    pub value: Option<Value>,
    /// `ZEND_ACC_DEPRECATED` (`#[\Deprecated]`): never substituted.
    pub deprecated: bool,
}

/// [`ZendCompile::class_consts`]: shared by the class's member compiles.
pub type ClassConsts = std::rc::Rc<std::cell::RefCell<Vec<ClassConstCt>>>;

/// A closure's declaration in the old unit's table by its start byte: its
/// index, and its bound variables (name, by reference, implicit) in
/// binding order.
#[derive(Clone)]
#[allow(clippy::type_complexity)]
pub struct ClosureDeclLookup(
    pub std::rc::Rc<dyn Fn(u32) -> Option<(u32, Vec<(Vec<u8>, bool, bool)>, ZStr)>>,
);

impl std::fmt::Debug for ClosureDeclLookup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ClosureDeclLookup")
    }
}

/// One function-shaped declaration the C-ops pass compiled
/// (`ZEND_DECLARE_FUNCTION` / `ZEND_DECLARE_LAMBDA_FUNCTION`): the entry
/// the unit's `DeclTable.functions` will carry once the second walk is
/// gone. `lc` is the declaration's name in its namespace, lower-cased;
/// `line` the declaration's first line; `nested` whether the declaration
/// sits inside a function, method or block rather than at the top level
/// (the unit table's `decls.functions` carries the nested ones too — the
/// old compiler pushed every table's declarations to the unit table).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FnRecord {
    /// The name as declared, lower-cased and namespace-prefixed.
    pub lc: Vec<u8>,
    /// The name as declared, with its case and namespace prefix kept —
    /// what the unit's `UserFunction.name` carries (declaration matching
    /// is case-insensitive; the stored name is for display and
    /// `closure_body` binding). Empty for a closure, whose name is
    /// synthesized from its scope and declaration site.
    pub name: Vec<u8>,
    /// The declaration's first line.
    pub line: u32,
    /// `ZEND_DECLARE_*` operands the emitted op consumed: the index into
    /// the frame's own op-array declaration table. Only set when the op
    /// was emitted from a lookup; the stage-3 re-indexing fills it in.
    pub idx: Option<u32>,
    /// A closure: the `uses` of the `ZEND_BIND_LEXICAL` ops emitted after
    /// its `ZEND_DECLARE_LAMBDA_FUNCTION` — each bound variable's name,
    /// by reference (`ZEND_BIND_REF`) and implicit (`ZEND_BIND_IMPLICIT`),
    /// in binding order. `None` for a named function or method.
    pub uses: Option<Vec<(Vec<u8>, bool, bool)>>,
    /// The declaration's first source byte (`closure_starts` /
    /// `anon_class_starts`' join key, C's `op_array` source offset); the
    /// start of a named function's `fn` keyword for `line` fidelity.
    pub start: u32,
    /// Whether the declaration is nested (not at the file's top level).
    pub nested: bool,
}

/// One class-shaped declaration the C-ops pass compiled
/// (`ZEND_DECLARE_CLASS`): the entry the unit's `DeclTable.classes` will
/// carry. The `ClassDecl` itself (all its fields, the `Rc` identity the
/// inheritance cache keys on) is built in stage 3 from these records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ClassRecord {
    /// The class name as declared, namespace-prefixed (not lower-cased:
    /// `zend_lookup_class` compares case-insensitively but the table's
    /// own name keeps the declaration's case).
    pub name: Vec<u8>,
    /// The declaration's first line.
    pub line: u32,
    /// The declaration's first source byte (`anon_class_starts`' join
    /// key for an anonymous class; the `class_decl` lookup's disambiguation
    /// for a named one, C's `zend_compile_file` declaration index).
    pub start: u32,
    /// Whether the declaration was early-bound (`zend_do_early_binding`:
    /// a class extending nothing but `parent`/interfaces already known).
    pub early_bound: bool,
    /// Whether the declaration is nested — inside a block, a condition or
    /// another declaration's body — rather than a top-level statement.
    /// Only a top-level class can be hoisted and early bound
    /// (`compiler/decl.rs::compile_class_stmt`: `top_level &&
    /// can_early_bind`), so this is what the builder's `hoisted_classes`
    /// rule keys on.
    pub nested: bool,
}

/// `FC(function_table)` of one compilation pass, recorded as the C-ops
/// pass compiles: the declarations the pass emitted `ZEND_DECLARE_*` ops
/// for, in declaration order. The unit's [`crate::opcode::DeclTable`] and
/// the `Rc<UserFunction>` hosts are built from these records once the
/// declarations compiler's second AST walk is deleted (issue #61); the
/// `closure_starts` / `anon_class_starts` maps mirror the table's, joining
/// a declaration site's source offset to its record.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct DeclRecorder {
    /// Function, method and closure declarations, in declaration order
    /// (the old compiler's `DeclTable.functions` order: nested tables'
    /// declarations pushed to the unit table as they are compiled).
    pub functions: Vec<FnRecord>,
    /// Class declarations, in declaration order.
    pub classes: Vec<ClassRecord>,
    /// One placeholder per attributed `const` statement (the table's
    /// `const_attributes` has the statements' attribute lists, in the
    /// file's order): the C-ops pass has no attribute lists of its own, so
    /// stage 3 of the merge sources them from the AST.
    pub const_attributes: Vec<Vec<u8>>,
    /// `DeclTable.closure_starts`: each closure declaration's first source
    /// byte to its index in [`Self::functions`].
    pub closure_starts: Vec<(u32, usize)>,
    /// `DeclTable.anon_class_starts`: each anonymous class's first source
    /// byte to its index in [`Self::classes`].
    pub anon_class_starts: Vec<(u32, usize)>,
    /// Compile-time warnings emitted while compiling ops (e.g.
    /// `Array to string conversion` when folding a constant array property
    /// name), replayed into the compiled unit's `warnings`.
    pub warnings: Vec<(i64, String, u32)>,
}

impl DeclRecorder {
    /// Merge a child pass's record (the declarations a function body, a
    /// closure body or a method body compiled) into this one: the child's
    /// declarations join the tables after everything recorded so far — the
    /// old compiler pushed a nested table's declarations to the unit table
    /// as the body compiled, before the enclosing declaration's own record
    /// — and the child's index references (`closure_starts` /
    /// `anon_class_starts` into `functions` / `classes`) shift by the
    /// tables' lengths at the merge, the child's indices being local to
    /// its own record.
    fn merge_child(&mut self, child: DeclRecorder) {
        let fbase = self.functions.len();
        let cbase = self.classes.len();
        self.functions.extend(child.functions);
        self.classes.extend(child.classes);
        self.const_attributes.extend(child.const_attributes);
        self.warnings.extend(child.warnings);
        for (start, i) in child.closure_starts {
            self.closure_starts.push((start, fbase + i));
        }
        for (start, i) in child.anon_class_starts {
            self.anon_class_starts.push((start, cbase + i));
        }
    }
}

/// What a call to an internal function is compiled from.
#[derive(Debug, Clone)]
pub struct Internal {
    /// A function this compiler leaves to the old ops (one that reads its
    /// caller's frame, returns by reference, or is `#[\NoDiscard]`).
    pub refused: bool,
    /// Whether a parameter is by reference (`ZEND_SEND_REF` and its kin:
    /// not ported yet).
    pub any_by_ref: bool,
    /// `ZEND_ACC_DEPRECATED` or `ZEND_ACC_NODISCARD`: called by
    /// `ZEND_DO_FCALL_BY_NAME` (`zend_get_call_op` with the result's use
    /// unknown).
    pub deprecated: bool,
    /// `required_num_args`.
    pub required: u32,
    /// `ZEND_ACC_VARIADIC`.
    pub variadic: bool,
    /// Each parameter's send mode: taken by reference, and `PREFER_REF`
    /// (the last one standing for the variadic arguments).
    pub ref_modes: Vec<(bool, bool)>,
    /// The parameters' names (`arg_info[i].name`).
    pub names: Vec<ZStr>,
}

/// A callee known at compile time, as `zend_compile_args_ex` reads its
/// `fbc`: each parameter's name (`zend_get_arg_num`) and send mode
/// (`zend_check_arg_send_type`).
#[derive(Debug, Clone)]
struct Fbc {
    /// `arg_info`: each parameter's name (`None` where this compiler does
    /// not keep it: a method's), whether it is taken by reference
    /// (`ZEND_SEND_BY_REF`, or `ZEND_SEND_PREFER_REF` with the next flag)
    /// and `ZEND_SEND_PREFER_REF`. A variadic parameter is the last.
    params: Vec<(Option<ZStr>, bool, bool)>,
    /// `ZEND_ACC_VARIADIC`: the last of `params` is variadic, not counted
    /// in `num_args`. `None`: not known (an argument past `params` is then
    /// sent as to a callee not known at compile time, which asks the callee
    /// when it runs).
    variadic: Option<bool>,
    /// A user function's `T`, `last_var` and `num_args`, for
    /// `zend_vm_calc_used_stack` (`None`: an internal function, whose frame
    /// is its header and its arguments).
    user: Option<(u32, u32, u32)>,
}

impl Fbc {
    /// A user function of the file, compiled to C's ops: its parameters
    /// are its first compiled variables (`zend_compile_params`).
    #[allow(clippy::cast_possible_truncation)] // a few thousand variables at most
    fn of_user(f: &ZendCompile) -> Fbc {
        Fbc {
            params: f
                .ref_params
                .iter()
                .enumerate()
                .map(|(i, &by_ref)| (f.vars.get(i).cloned(), by_ref, false))
                .collect(),
            variadic: Some(f.variadic),
            user: Some((f.t, f.vars.len() as u32, f.num_args)),
        }
    }

    /// A user function declared before the compile ([`KnownUser`]).
    fn of_known_user(u: &KnownUser) -> Fbc {
        Fbc {
            params: u
                .ref_params
                .iter()
                .enumerate()
                .map(|(i, &by_ref)| (u.names.get(i).cloned(), by_ref, false))
                .collect(),
            variadic: Some(u.variadic),
            user: Some((u.t, u.last_var, u.num_args)),
        }
    }

    /// An internal function.
    fn of_internal(info: &Internal) -> Fbc {
        Fbc {
            params: info
                .ref_modes
                .iter()
                .enumerate()
                .map(|(i, &(by_ref, prefer))| (info.names.get(i).cloned(), by_ref, prefer))
                .collect(),
            variadic: Some(info.variadic),
            user: None,
        }
    }

    /// A method: each parameter taken by reference or not, whether the
    /// last is variadic when that is known, and the parameters' names.
    fn of_method(by_ref: &[bool], variadic: Option<bool>, names: &[ZStr]) -> Fbc {
        Fbc {
            params: by_ref
                .iter()
                .enumerate()
                .map(|(i, &r)| (names.get(i).cloned(), r, false))
                .collect(),
            variadic,
            user: None,
        }
    }

    /// `num_args`: the parameters declared before a variadic one.
    fn num_args(&self) -> usize {
        self.params
            .len()
            .saturating_sub(usize::from(self.variadic == Some(true)))
    }

    /// `zend_get_arg_num`: the number of the parameter named `name` (the
    /// variadic one not included), `Some(None)` for none (`(uint32_t) -1`:
    /// an unknown name, or one a variadic parameter collects); `None` when
    /// the parameters' names are not known here.
    #[allow(clippy::cast_possible_truncation, clippy::option_option)] // known / unknown / none
    fn arg_num(&self, name: &[u8]) -> Option<Option<u32>> {
        let declared = &self.params[..self.num_args()];
        if declared.iter().any(|p| p.0.is_none()) {
            return None;
        }
        Some(
            declared
                .iter()
                .position(|p| p.0.as_ref().is_some_and(|n| n.as_bytes() == name))
                .map(|i| i as u32 + 1),
        )
    }

    /// `zend_check_arg_send_type` of argument `arg_num` (from 1): taken by
    /// reference, and `ZEND_SEND_PREFER_REF` (past the declared parameters,
    /// the variadic one's mode, else by value); `None` when it is not known.
    fn send_mode(&self, arg_num: u32) -> Option<(bool, bool)> {
        let i = usize::try_from(arg_num.checked_sub(1)?).ok()?;
        if i < self.num_args() {
            return self.params.get(i).map(|p| (p.1, p.2));
        }
        match self.variadic {
            Some(true) => self.params.last().map(|p| (p.1, p.2)),
            Some(false) => Some((false, false)),
            None => None,
        }
    }

    /// `zend_vm_calc_used_stack(num_args, fbc)` in bytes.
    #[allow(clippy::cast_possible_truncation)]
    fn used_stack(&self, num_args: u32) -> u32 {
        let extra = match self.user {
            Some((t, last_var, fn_num_args)) => t + last_var - fn_num_args.min(num_args),
            None => 0,
        };
        (crate::vm_stack::CALL_FRAME_SLOT as u32 + num_args + extra) * size_of::<Value>() as u32
    }
}

/// What `zend_compile_args_ex` gives `zend_compile_call_partial` for the
/// arguments of a partial application
/// ([`ZendCompile::compile_args_partial`]).
#[derive(Debug)]
struct PartialArgs {
    /// `arg_count`: the arguments sent by position, placeholders included
    /// (`...` is not one).
    arg_count: u32,
    /// `uses_variadic_placeholder`: `...` is among them.
    uses_variadic_placeholder: bool,
    /// `named_positions`: each placeholder sent by name, its ordinal among
    /// them in syntax order (`None`: `IS_UNDEF`, there is none).
    named_positions: Option<php_runtime::HashTable>,
}

type R<T> = Result<T, CompileFail>;

impl ZendCompile {
    /// `zend_try_compile_cv` with `BP_VAR_R`: reading `$http_response_header`
    /// before this op array has assigned it emits the compile-time deprecation.
    #[inline]
    fn lookup_cv_r(&mut self, name: &[u8], line: u32) -> u32 {
        if php_runtime::hint::unexpected(
            !self.http_response_header_assigned && name == b"http_response_header",
        ) {
            self.push_http_response_header_deprecation(line);
        }
        self.lookup_cv(name)
    }

    /// `zend_try_compile_cv` with `BP_VAR_W` and `zend_compile_params`:
    /// writing `$http_response_header` silences later reads in this op array.
    #[inline]
    fn lookup_cv_w(&mut self, name: &[u8]) -> u32 {
        if php_runtime::hint::unexpected(name == b"http_response_header") {
            self.http_response_header_assigned = true;
        }
        self.lookup_cv(name)
    }

    #[cold]
    fn push_http_response_header_deprecation(&mut self, line: u32) {
        self.record.warnings.push((
            8192,
            "The predefined locally scoped $http_response_header variable is deprecated, call http_get_last_response_headers() instead".to_string(),
            line,
        ));
    }

    /// `lookup_cv`: the byte offset of compiled variable `name`, added when
    /// new.
    #[allow(clippy::cast_possible_truncation)] // a few thousand variables at most
    fn lookup_cv(&mut self, name: &[u8]) -> u32 {
        // Linear scan for small functions (avoids allocating/hashing a map
        // for the >95% of PHP functions with <= 16 compiled variables);
        // switches to FxHashMap above 16 so large functions are not quadratic.
        if self.vars.len() <= 16 && self.var_index.is_empty() {
            if let Some(i) = self.vars.iter().position(|v| v.as_bytes() == name) {
                return ex_num_to_var(i as u32);
            }
            let i = self.vars.len();
            self.vars.push(ZStr::from(name).into_interned());
            return ex_num_to_var(i as u32);
        }
        if self.var_index.len() != self.vars.len() {
            self.var_index = self
                .vars
                .iter()
                .enumerate()
                .map(|(i, v)| (v.as_bytes().to_vec(), i as u32))
                .collect();
        }
        let i = match self.var_index.get(name) {
            Some(&i) => i as usize,
            None => {
                self.vars.push(ZStr::from(name).into_interned());
                self.var_index
                    .insert(name.to_vec(), (self.vars.len() - 1) as u32);
                self.vars.len() - 1
            }
        };
        ex_num_to_var(i as u32)
    }

    /// `zend_add_literal`.
    #[allow(clippy::cast_possible_truncation)]
    fn add_literal(&mut self, v: Value) -> u32 {
        // `zend_insert_literal`: a string literal is interned
        // (`zval_make_interned_string`), and so are an array literal's.
        let v = match v.into_owned() {
            php_runtime::Owned::Str(s) => Value::Str(s.into_interned()),
            php_runtime::Owned::Array(mut a) => {
                crate::compiler::intern_array_strings(&mut a);
                Value::Array(a)
            }
            other => Value::from(other),
        };
        self.literals.push(v);
        (self.literals.len() - 1) as u32
    }

    /// `zend_handle_numeric_dim`'s second literal: a numeric string offset
    /// made an integer keeps the string right after it, for `ArrayAccess`
    /// (bug #63217), the integer's `Z_EXTRA` `ZEND_EXTRA_VALUE`.
    fn numeric_dim_original(&mut self, at: usize, orig: Option<Value>) {
        if let Some(o) = orig {
            let c = self.add_literal(o);
            debug_assert_eq!(self.ops[at].op2 + 1, c, "the string right after the offset");
            self.literals[self.ops[at].op2 as usize].set_extra(ZEND_EXTRA_VALUE);
        }
    }

    /// `get_temporary_variable`.
    fn get_temporary_variable(&mut self) -> u32 {
        self.t += 1;
        self.t - 1
    }

    /// `SET_NODE`: the operand's type and value.
    fn set_node(&mut self, n: Znode) -> (u8, u32) {
        match n {
            Znode::Unused => (IS_UNUSED, 0),
            Znode::Const(v) => (IS_CONST, self.add_literal(v)),
            Znode::Tmp(t) => (IS_TMP_VAR, t),
            Znode::Var(t) => (crate::zend_op::IS_VAR, t),
            Znode::Cv(c) => (IS_CV, c),
        }
    }

    /// `get_next_op`.
    fn get_next_op(&mut self, opcode: u8) -> usize {
        // `zend_compile_call_common`: the call op of arguments that may
        // leave extra named ones.
        let extended_value = if matches!(
            opcode,
            op::DO_FCALL | op::DO_FCALL_BY_NAME | op::DO_UCALL | op::DO_ICALL
        ) && std::mem::take(&mut self.extra_named_args)
        {
            ZEND_FCALL_MAY_HAVE_EXTRA_NAMED_PARAMS
        } else {
            0
        };
        self.ops.push(ZendOp {
            handler: 0,
            op1: 0,
            op2: 0,
            result: 0,
            extended_value,
            lineno: self.line,
            opcode,
            op1_type: IS_UNUSED,
            op2_type: IS_UNUSED,
            result_type: IS_UNUSED,
        });
        self.ops.len() - 1
    }

    /// `zend_emit_op_tmp` (`zend_emit_op` without a result when `tmp` is
    /// false): the op, and its result as a temporary.
    /// [`Self::get_next_op`] with `opline->lineno = line` set afterwards, as
    /// `zend_compile_call_common` does for a call's `ZEND_DO_*` op: the op is
    /// on the call's line, and the line being compiled (`CG(zend_lineno)`)
    /// stays the one the arguments' compile left.
    fn get_next_op_at(&mut self, opcode: u8, line: u32) -> usize {
        let at = self.get_next_op(opcode);
        self.ops[at].lineno = line;
        at
    }

    fn emit_op(&mut self, opcode: u8, op1: Znode, op2: Znode, tmp: bool) -> (usize, Znode) {
        let at = self.get_next_op(opcode);
        let (t1, v1) = self.set_node(op1);
        let (t2, v2) = self.set_node(op2);
        let o = &mut self.ops[at];
        (o.op1_type, o.op1, o.op2_type, o.op2) = (t1, v1, t2, v2);
        if !tmp {
            return (at, Znode::Unused);
        }
        let r = self.get_temporary_variable();
        let o = &mut self.ops[at];
        (o.result_type, o.result) = (IS_TMP_VAR, r);
        (at, Znode::Tmp(r))
    }

    /// `zend_emit_jump`: a `ZEND_JMP` to op `target`.
    #[allow(clippy::cast_possible_truncation)]
    fn emit_jump(&mut self, target: usize) -> usize {
        let at = self.get_next_op(op::JMP);
        self.ops[at].op1 = target as u32;
        at
    }

    /// `zend_emit_cond_jump`: `opcode` on `cond` to op `target`.
    #[allow(clippy::cast_possible_truncation)]
    fn emit_cond_jump(&mut self, opcode: u8, cond: Znode, target: usize) -> usize {
        // A comparison whose result only this jump reads branches itself
        // (`zend_is_smart_branch`).
        if let (Znode::Tmp(t), Some(last)) = (&cond, self.ops.last_mut()) {
            if last.result_type == IS_TMP_VAR && last.result == *t && is_smart_branch(last.opcode) {
                last.result_type = IS_TMP_VAR
                    | if opcode == op::JMPZ {
                        crate::zend_op::IS_SMART_BRANCH_JMPZ
                    } else {
                        crate::zend_op::IS_SMART_BRANCH_JMPNZ
                    };
            }
        }
        let (at, _) = self.emit_op(opcode, cond, Znode::Unused, false);
        self.ops[at].op2 = target as u32;
        at
    }

    /// `zend_do_free`: an expression statement's unused result. An
    /// assignment's or pre-increment's result is not made at all; any other
    /// temporary is freed (`ZEND_FREE`, not ported yet).
    fn do_free(&mut self, n: &Znode) -> R<()> {
        if let Znode::Tmp(t) = *n {
            // The op that made it, past `OP_DATA` and `ZEND_END_SILENCE`.
            let at = self
                .ops
                .iter()
                .rposition(|o| o.opcode != op::OP_DATA && o.opcode != op::END_SILENCE);
            if let Some(last) = at.map(|i| &mut self.ops[i]) {
                if last.result_type == IS_TMP_VAR && last.result == t {
                    match last.opcode {
                        // `zend_op_may_elide_result`.
                        op::ASSIGN
                        | op::ASSIGN_DIM
                        | op::ASSIGN_OBJ
                        | op::ASSIGN_OP
                        | op::PRE_INC
                        | op::PRE_DEC
                        | op::PRE_INC_OBJ
                        | op::PRE_DEC_OBJ
                        | op::PRE_INC_STATIC_PROP
                        | op::PRE_DEC_STATIC_PROP
                        | op::ASSIGN_STATIC_PROP
                        | op::ASSIGN_DIM_OP
                        | op::ASSIGN_OBJ_OP
                        | op::ASSIGN_STATIC_PROP_OP
                        | op::DO_FCALL
                        | op::DO_ICALL
                        | op::DO_UCALL
                        | op::DO_FCALL_BY_NAME
                        | op::YIELD
                        | op::YIELD_FROM
                        | op::INCLUDE_OR_EVAL => {
                            last.result_type = IS_UNUSED;
                            return Ok(());
                        }
                        // `$i++` as `++$i`.
                        op::POST_INC
                        | op::POST_DEC
                        | op::POST_INC_OBJ
                        | op::POST_DEC_OBJ
                        | op::POST_INC_STATIC_PROP
                        | op::POST_DEC_STATIC_PROP => {
                            last.opcode -= 2;
                            last.result_type = IS_UNUSED;
                            return Ok(());
                        }
                        // Boolean results need no freeing.
                        op::BOOL | op::BOOL_NOT => return Ok(()),
                        _ => {}
                    }
                }
            }
            self.emit_op(op::FREE, Znode::Tmp(t), Znode::Unused, false);
            return Ok(());
        }
        if let Znode::Var(v) = *n {
            // A call's unused result is not made (`zend_do_free`).
            let at = self.ops.iter().rposition(|o| o.opcode != op::OP_DATA);
            if let Some(last) = at.map(|i| &mut self.ops[i]) {
                if last.result_type == crate::zend_op::IS_VAR && last.result == v {
                    if !(op::FRAMELESS_ICALL_0..=op::FRAMELESS_ICALL_3).contains(&last.opcode) {
                        last.result_type = IS_UNUSED;
                        return Ok(());
                    }
                    self.emit_op(op::FREE, Znode::Var(v), Znode::Unused, false);
                    return Ok(());
                }
            }
            // Further back: a list's container read by `ZEND_FETCH_LIST_*`, or
            // `new`'s object, is freed; any other definition makes nothing.
            for o in self.ops.iter().rev() {
                if matches!(o.opcode, op::FETCH_LIST_R | op::FETCH_LIST_W)
                    && o.op1_type == crate::zend_op::IS_VAR
                    && o.op1 == v
                {
                    self.emit_op(op::FREE, Znode::Var(v), Znode::Unused, false);
                    return Ok(());
                }
                if o.result_type == crate::zend_op::IS_VAR && o.result == v {
                    if o.opcode == op::NEW {
                        self.emit_op(op::FREE, Znode::Var(v), Znode::Unused, false);
                    }
                    return Ok(());
                }
            }
            return Ok(());
        }
        // A compiled variable (`$x;`): nothing to free, nothing emitted.
        Ok(())
    }

    /// `zend_compile_call_common` of a first-class callable (`f(...)`,
    /// `$f(...)`, `$o->m(...)`, `A::m(...)`): the call's `INIT` op with no
    /// argument, then `ZEND_CALLABLE_CONVERT` where the call's op would be,
    /// its `extended_value` a cache slot for a function called by name
    /// (`ZEND_INIT_FCALL`, `ZEND_INIT_FCALL_BY_NAME`,
    /// `ZEND_INIT_NS_FCALL_BY_NAME`: its closure is made once a request)
    /// and `-1` for any other callee. The callee is compiled as a call's,
    /// without the special functions' own ops, a frameless call or
    /// `assert()`'s compile (`zend_compile_call`'s `is_callable_convert`).
    /// `None` when `e` is not one. (A partial application, `f(?, 1)`, is
    /// compiled by its call's own compile, which ends in
    /// [`Self::compile_call_partial`]; `$o?->m(...)` and `new A(...)` are
    /// the old compiler's compile errors.)
    fn compile_callable_convert(&mut self, e: &Expr) -> R<Option<Znode>> {
        use php_parser::ast::{ArgList, ClassRef, MemberName};
        let args = match &e.kind {
            ExprKind::Call { args, .. }
            | ExprKind::MethodCall { args, .. }
            | ExprKind::StaticCall { args, .. }
                if args.is_first_class_callable() =>
            {
                args
            }
            _ => return Ok(None),
        };
        let none = ArgList {
            args: Vec::new(),
            span: args.span,
        };
        self.func_arg = false;
        let r = match &e.kind {
            ExprKind::Call { callee, .. } => {
                self.call_fa = false;
                self.fcc = true;
                let r = self.compile_call(callee, &none);
                self.fcc = false;
                r?
            }
            // (`$this?->m(...)`: `$this` is never null, so no `JMP_NULL` is
            // emitted and C makes the closure; any other nullsafe call is
            // "Cannot combine nullsafe operator with Closure creation", the
            // old compiler's compile error.)
            ExprKind::MethodCall {
                object,
                name,
                nullsafe,
                ..
            } if !*nullsafe
                || matches!(&object.kind, ExprKind::Var(VarName::Name(n)) if &*n.name == b"this") =>
            {
                let checkpoint = self.sc_jumps.len();
                let r = self.compile_method_call(object, name, &none, false)?;
                if self.sc_jumps.len() != checkpoint {
                    return Err(cerr(
                        "Cannot combine nullsafe operator with Closure creation",
                        e.span.line,
                    ));
                }
                r
            }
            ExprKind::MethodCall { nullsafe: true, .. } => {
                return Err(cerr(
                    "Cannot combine nullsafe operator with Closure creation",
                    e.span.line,
                ));
            }
            ExprKind::StaticCall { class, name, .. } => match (&**class, name) {
                (ClassRef::Name(n), MemberName::Ident(m)) => {
                    self.compile_static_call(n, &m.name, &none, m.span.line)?
                }
                (_, MemberName::Ident(m)) if parent_hook_call_of(class, &m.name).is_some() => {
                    return Err(cerr(
                        "Cannot create Closure for parent property hook call",
                        e.span.line,
                    ));
                }
                (_, MemberName::Ident(m)) => {
                    self.compile_dynamic_class_static_call(class, &m.name, &none, m.span.line)?
                }
                (_, MemberName::Expr(m)) => {
                    self.compile_static_call_dynamic_name(class, m, &none, e.span.line)?
                }
            },
            _ => return Err(unsup()),
        };
        let Znode::Tmp(t) = r else {
            return Err(unsup());
        };
        // The call's op, emitted last after its `INIT` op (nothing is
        // sent), is the conversion.
        let n = self.ops.len();
        if n < 2 {
            return Err(unsup());
        }
        let init = self.ops[n - 2].opcode;
        let by_name = matches!(
            init,
            op::INIT_FCALL | op::INIT_FCALL_BY_NAME | op::INIT_NS_FCALL_BY_NAME
        );
        if !by_name
            && !matches!(
                init,
                op::INIT_DYNAMIC_CALL | op::INIT_METHOD_CALL | op::INIT_STATIC_METHOD_CALL
            )
        {
            return Err(unsup());
        }
        let call = &self.ops[n - 1];
        if !matches!(
            call.opcode,
            op::DO_UCALL | op::DO_ICALL | op::DO_FCALL | op::DO_FCALL_BY_NAME
        ) || call.result_type != IS_TMP_VAR
            || call.result != t
        {
            return Err(unsup());
        }
        let slot = if by_name {
            self.alloc_cache_slot()
        } else {
            u32::MAX
        };
        // In a constant expression a static method's callable is
        // `zend_ast_evaluate`'s (`ZEND_AST_STATIC_CALL`), which resolves
        // the method by rules of its own.
        if self.const_expr
            && init == op::INIT_STATIC_METHOD_CALL
            && self.ops[n - 2].op2_type == IS_CONST
            && self.ops[n - 2].op1_type != crate::zend_op::IS_VAR
        {
            self.ops[n - 2].extended_value = CONST_EXPR_FCC;
        }
        let o = &mut self.ops[n - 1];
        o.opcode = op::CALLABLE_CONVERT;
        o.extended_value = slot;
        Ok(Some(Znode::Tmp(t)))
    }

    /// `zend_compile_expr`: the expression compiled, then the
    /// `ZEND_JMP_NULL`s of a nullsafe chain it is the outermost node of
    /// given their target (the op after it) and its result
    /// (`zend_short_circuiting_commit`).
    fn compile_expr(&mut self, e: &Expr) -> R<Znode> {
        let frame = if let Some(ref mut lim) = self.stack_limit {
            let f = crate::compiler::stack::expr_frame_bytes(&e.kind);
            let next = lim.used.saturating_add(f);
            if next > lim.size {
                return Err(cerr(
                    format!(
                        "Maximum call stack size of {} bytes (zend.max_allowed_stack_size - zend.reserved_stack_size) reached during compilation. Try splitting expression",
                        lim.size
                    ),
                    e.span.line,
                ));
            }
            lim.used = next;
            f
        } else {
            0
        };
        let inner = std::mem::take(&mut self.sc_inner);
        let checkpoint = self.sc_jumps.len();
        let r = self.compile_expr_inner(e);
        if let Some(ref mut lim) = self.stack_limit {
            lim.used = lim.used.saturating_sub(frame);
        }
        let r = r?;
        if !inner {
            self.short_circuiting_commit(checkpoint, &r, 0);
        }
        Ok(r)
    }

    /// `zend_short_circuiting_commit`: every `ZEND_JMP_NULL` since
    /// `checkpoint` jumps to the next op, its result the chain's
    /// (`kind`: `ZEND_SHORT_CIRCUITING_CHAIN_EXPR` 0, `_ISSET` 1,
    /// `_EMPTY` 2).
    #[allow(clippy::cast_possible_truncation)]
    fn short_circuiting_commit(&mut self, checkpoint: usize, result: &Znode, kind: u32) {
        while self.sc_jumps.len() > checkpoint {
            let Some(at) = self.sc_jumps.pop() else { break };
            let next = self.ops.len() as u32;
            let o = &mut self.ops[at];
            o.op2 = next;
            match result {
                Znode::Tmp(r) => (o.result_type, o.result) = (IS_TMP_VAR, *r),
                Znode::Var(r) => (o.result_type, o.result) = (crate::zend_op::IS_VAR, *r),
                _ => {}
            }
            o.extended_value |= kind;
        }
    }

    /// `zend_emit_jmp_null`: `ZEND_JMP_NULL` of a nullsafe access's
    /// object, left for the chain's outermost node to commit (`is`:
    /// `ZEND_JMP_NULL_BP_VAR_IS`, an undefined variable read quietly).
    fn emit_jmp_null(&mut self, obj: Znode, is: bool) {
        let (at, _) = self.emit_op(op::JMP_NULL, obj, Znode::Unused, false);
        if is {
            self.ops[at].extended_value |= 4;
        }
        self.sc_jumps.push(at);
    }

    /// `zend_ast_create_znode`: an expression standing for the compiled
    /// operand `node`, on the line being compiled: a constant fetch under
    /// a name no source can spell, which [`Self::compile_expr_inner`]
    /// answers with the node. As C's `ZEND_AST_ZNODE` it is no variable
    /// and no call: an argument made of it is sent by value.
    fn znode_expr(&mut self, node: Znode, mut span: php_parser::ast::Span) -> Expr {
        let mut name = b"\0znode:".to_vec();
        name.extend_from_slice(self.znodes.len().to_string().as_bytes());
        self.znodes.push(Some(node));
        span.line = self.line;
        Expr::new(
            ExprKind::Const(php_parser::ast::Name {
                kind: php_parser::ast::NameKind::FullyQualified,
                name,
                span,
            }),
            span,
        )
    }

    /// The operand a [`Self::znode_expr`] name stands for.
    fn znode_of(&mut self, name: &[u8]) -> Option<Znode> {
        let i: usize = std::str::from_utf8(name.strip_prefix(b"\0znode:")?)
            .ok()?
            .parse()
            .ok()?;
        self.znodes.get_mut(i)?.take()
    }

    /// `zend_compile_pipe` (`operand |> callable`): the operand compiled
    /// down to a value first (a variable's copied to a temporary,
    /// `ZEND_QM_ASSIGN`, so that it is never passed by reference), then the
    /// call of the callable with it: `f(operand)` for `f(...)` or a partial
    /// application with one placeholder on the right
    /// (`zend_partial_apply`), else the callable's value, compiled after
    /// the operand, called with it. The call is compiled for the context
    /// the pipe is in.
    fn compile_pipe(&mut self, left: &Expr, right: &Expr, span: php_parser::ast::Span) -> R<Znode> {
        use php_parser::ast::{Arg, ArgKind, ArgList, Callee};
        let fa = std::mem::take(&mut self.func_arg);
        let send = std::mem::take(&mut self.send_arg);
        let operand = match self.compile_expr(left)? {
            n @ (Znode::Cv(_) | Znode::Var(_)) => {
                self.emit_op(op::QM_ASSIGN, n, Znode::Unused, true).1
            }
            n => n,
        };
        let arg = self.znode_expr(operand, left.span);
        let call = if let Some(call) = self.pipe_partial_apply(right, &arg) {
            call
        } else {
            let callable = self.compile_expr(right)?;
            let callee = self.znode_expr(callable, right.span);
            Expr::new(
                ExprKind::Call {
                    callee: Box::new(Callee::Expr(callee)),
                    args: Box::new(ArgList {
                        args: vec![Arg {
                            kind: ArgKind::Positional(arg),
                            span: left.span,
                        }],
                        span,
                    }),
                },
                span,
            )
        };
        self.func_arg = fa;
        self.send_arg = send;
        self.compile_expr(&call)
    }

    /// `zend_compile_expr_inner`.
    fn compile_expr_inner(&mut self, e: &Expr) -> R<Znode> {
        // `ZEND_AST_ZNODE`: an operand compiled before, standing in the
        // expression ([`Self::znode_expr`]).
        if let ExprKind::Const(n) = &e.kind {
            if let Some(node) = self.znode_of(&n.name) {
                self.line = e.span.line;
                return Ok(node);
            }
        }
        // (`CG(zend_lineno) = zend_ast_get_lineno(ast)` comes first: a
        // memoized expression fetched again still moves the line.)
        self.line = e.span.line;
        // (An array literal's line is its first element's:
        // `zend_ast_create_list` of the first pair takes the line of its
        // value, `ZEND_AST_ARRAY_ELEM`'s first child.)
        if let ExprKind::Array { items, .. } = &e.kind {
            if let Some(Some(first)) = items.first() {
                self.line = first.value.span.line;
            }
        }
        if self.memoize_mode != 0 {
            return self.compile_memoized_expr(e);
        }
        if let ExprKind::Pipe { left, right } = &e.kind {
            return self.compile_pipe(left, right, e.span);
        }
        // `f(...)`, `$o->m(...)`, `A::m(...)`: `ZEND_CALLABLE_CONVERT`.
        if let Some(r) = self.compile_callable_convert(e)? {
            return Ok(r);
        }
        match &e.kind {
            ExprKind::Int(i) => Ok(Znode::Const(Value::Int(*i))),
            ExprKind::Const(name) => self.compile_const(name),
            ExprKind::Float(f) => Ok(Znode::Const(Value::Float(*f))),
            ExprKind::String(s) => Ok(Znode::Const(Value::Str(ZStr::from(&s[..])))),
            ExprKind::Var(VarName::Name(n)) if is_simple_cv(&n.name) => {
                Ok(Znode::Cv(self.lookup_cv_r(&n.name, e.span.line)))
            }
            // An auto global (`zend_compile_simple_var_no_cv`).
            ExprKind::Var(VarName::Name(n)) if is_auto_global(&n.name) => Ok(self
                .compile_global_fetch(
                    Znode::Const(Value::Str(ZStr::from(&n.name[..]))),
                    false,
                    e.span.line,
                )),
            // `$$name` (`zend_compile_simple_var_no_cv`): `ZEND_FETCH_R` in
            // the frame's symbol table.
            ExprKind::Var(VarName::Expr(name)) => {
                let (n, ext) = self.compile_var_name(name)?;
                Ok(self.compile_var_fetch(n, ext, false, e.span.line))
            }
            // `$GLOBALS` whole (`zend_compile_simple_var`'s
            // `is_globals_fetch`): `ZEND_FETCH_GLOBALS`, a copy of the table.
            ExprKind::Var(VarName::Name(n)) if &*n.name == b"GLOBALS" => {
                self.line = e.span.line;
                Ok(self
                    .emit_op(op::FETCH_GLOBALS, Znode::Unused, Znode::Unused, true)
                    .1)
            }
            ExprKind::Var(VarName::Name(n)) if &*n.name == b"this" => {
                // `zend_compile_simple_var` of `$this`: `ZEND_FETCH_THIS`,
                // where it is guaranteed or not (a file's or an `eval()`'s
                // code, a static or free function: the error is the op's).
                self.line = e.span.line;
                Ok(self
                    .emit_op(op::FETCH_THIS, Znode::Unused, Znode::Unused, true)
                    .1)
            }
            ExprKind::Assign { target, value } => {
                if let ExprKind::Array { items, syntax } = &target.kind {
                    return self
                        .compile_list_assign_expr(items, *syntax, value, false)
                        .map(|r| r.unwrap_or(Znode::Unused));
                }
                self.compile_assign_to(target, AssignSrc::Expr(value), e.span.line)
            }
            ExprKind::AssignRef { target, value } => {
                let stmt = std::mem::take(&mut self.assign_ref_stmt);
                let r = self.compile_assign_ref(target, RefSrc::Expr(value), e.span.line)?;
                // `zend_compile_assign_ref` for `BP_VAR_R`: the result is
                // read through `ZEND_QM_ASSIGN`, a TMP holding the
                // dereferenced value (GH-20628).
                if stmt || matches!(r, Znode::Unused) {
                    Ok(r)
                } else {
                    Ok(self.emit_op(op::QM_ASSIGN, r, Znode::Unused, true).1)
                }
            }
            ExprKind::Binary {
                op: bop @ (BinaryOp::BoolAnd | BinaryOp::BoolOr),
                left,
                right,
            } => self.compile_short_circuiting(*bop == BinaryOp::BoolAnd, left, right, e.span.line),
            ExprKind::Isset(vars) => {
                // `isset($a, $b)` is `isset($a) && isset($b)` (the
                // parser's `ZEND_AST_AND`).
                let Some((first, rest)) = vars.split_first() else {
                    return Err(unsup());
                };
                let mut r = self.compile_isset_or_empty(first, false, e.span.line)?;
                for v in rest {
                    r = self.compile_and_then(
                        r,
                        |c| c.compile_isset_or_empty(v, false, e.span.line),
                        e.span.line,
                    )?;
                }
                Ok(r)
            }
            ExprKind::Empty(var) => self.compile_isset_or_empty(var, true, e.span.line),
            ExprKind::Interpolated(parts) => self.compile_encaps_list(parts, e.span.line),
            ExprKind::ClassName(class) => {
                // `zend_compile_class_name`. A string literal (or literals
                // concatenated, which `zend_ast_create_concat_op` folds as
                // the file parses) names the class
                // (`zend_try_compile_const_expr_resolve_class_name`): fully
                // qualified (`zend_resolve_class_name`, `ZEND_NAME_FQ`: one
                // leading backslash dropped), or `self`, `parent`, `static`.
                if let php_parser::ast::ClassRef::Expr(x) = &**class {
                    if let Some(s) = parse_folded_string(x) {
                        use php_parser::ast::NameKind;
                        let special = |n: &[u8]| {
                            [&b"self"[..], b"parent", b"static"]
                                .iter()
                                .any(|k| n.eq_ignore_ascii_case(k))
                        };
                        let (kind, name) = if special(&s) {
                            (NameKind::Unqualified, s)
                        } else if let Some(rest) = s.strip_prefix(b"\\") {
                            if special(rest) {
                                return Err(cerr(
                                    format!(
                                        "'\\{}' is an invalid class name",
                                        php_runtime::message::text(rest)
                                    ),
                                    x.span.line,
                                ));
                            }
                            (NameKind::FullyQualified, rest.to_vec())
                        } else {
                            (NameKind::FullyQualified, s)
                        };
                        let named = Expr {
                            kind: ExprKind::ClassName(Box::new(php_parser::ast::ClassRef::Name(
                                php_parser::ast::Name {
                                    kind,
                                    name,
                                    span: x.span,
                                },
                            ))),
                            span: e.span,
                        };
                        return self.compile_expr_inner(&named);
                    }
                }
                match &**class {
                    php_parser::ast::ClassRef::Name(n)
                        if n.kind != php_parser::ast::NameKind::Qualified
                            && n.name.eq_ignore_ascii_case(b"self")
                            && self.class_name.is_some()
                            && self.scope_known() =>
                    {
                        // `self::class` in a class's method: its name
                        // (`zend_try_compile_const_expr_resolve_class_name`).
                        Ok(Znode::Const(Value::Str(
                            self.class_name.clone().unwrap_or_else(ZStr::empty),
                        )))
                    }
                    php_parser::ast::ClassRef::Name(n)
                        if n.kind != php_parser::ast::NameKind::Qualified
                            && n.name.eq_ignore_ascii_case(b"static")
                            && (self.class_lc.is_some() || self.in_closure) =>
                    {
                        // `static::class`: `ZEND_FETCH_CLASS_NAME` with the
                        // fetch type in `op1.num`.
                        self.line = e.span.line;
                        let (at, r) =
                            self.emit_op(op::FETCH_CLASS_NAME, Znode::Unused, Znode::Unused, true);
                        self.ops[at].op1 = ZEND_FETCH_CLASS_STATIC;
                        Ok(r)
                    }
                    // `self::class` where the scope is not known (a
                    // trait's, a closure's): `ZEND_FETCH_CLASS_NAME` of
                    // `self`.
                    php_parser::ast::ClassRef::Name(n)
                        if n.kind != php_parser::ast::NameKind::Qualified
                            && n.name.eq_ignore_ascii_case(b"self")
                            && (self.in_trait || self.in_closure) =>
                    {
                        self.line = e.span.line;
                        let (at, r) =
                            self.emit_op(op::FETCH_CLASS_NAME, Znode::Unused, Znode::Unused, true);
                        self.ops[at].op1 = ZEND_FETCH_CLASS_SELF;
                        Ok(r)
                    }
                    // `self::class`, `parent::class`, `static::class`
                    // anywhere else (no class here, or its parent's name):
                    // `ZEND_FETCH_CLASS_NAME` of the fetch type, resolved
                    // (or an `Error`) at run time.
                    php_parser::ast::ClassRef::Name(n)
                        if n.kind != php_parser::ast::NameKind::Qualified
                            && [&b"self"[..], b"parent", b"static"]
                                .iter()
                                .any(|k| n.name.eq_ignore_ascii_case(k)) =>
                    {
                        self.line = e.span.line;
                        let (at, r) =
                            self.emit_op(op::FETCH_CLASS_NAME, Znode::Unused, Znode::Unused, true);
                        self.ops[at].op1 = if n.name.eq_ignore_ascii_case(b"self") {
                            ZEND_FETCH_CLASS_SELF
                        } else if n.name.eq_ignore_ascii_case(b"parent") {
                            ZEND_FETCH_CLASS_PARENT
                        } else {
                            ZEND_FETCH_CLASS_STATIC
                        };
                        Ok(r)
                    }
                    php_parser::ast::ClassRef::Name(n) => {
                        // A named class: its name, resolved at compile time.
                        Ok(Znode::Const(Value::Str(ZStr::from(
                            self.plain_class_name(n)?,
                        ))))
                    }
                    php_parser::ast::ClassRef::Expr(x) => {
                        if self.const_expr {
                            return Err(cerr(
                                "(expression)::class cannot be used in constant expressions",
                                e.span.line,
                            ));
                        }
                        // `$obj::class`: the object's class's name at run
                        // time (a constant is a compile error).
                        if matches!(x.kind, ExprKind::Int(_) | ExprKind::Float(_)) {
                            return Err(cerr("Illegal class name", x.span.line));
                        }
                        let n = self.compile_expr(x)?;
                        if let Znode::Const(v) = &n {
                            return Err(cerr(
                                format!("Cannot use \"::class\" on {}", v.value_name()),
                                x.span.line,
                            ));
                        }
                        self.line = e.span.line;
                        Ok(self.emit_op(op::FETCH_CLASS_NAME, n, Znode::Unused, true).1)
                    }
                }
            }
            ExprKind::ClassConst {
                class,
                name: php_parser::ast::MemberName::Ident(cn),
            } => {
                // `zend_compile_class_const` of a named class (or of a
                // constant expression naming one, `zend_eval_const_expr`).
                let named = match &**class {
                    php_parser::ast::ClassRef::Expr(x) => match self.eval_const_expr(x) {
                        Some(v) => {
                            let Some(name) = v.as_str() else {
                                return Err(cerr("Illegal class name", x.span.line));
                            };
                            let name = name.as_bytes();
                            Some(php_parser::ast::ClassRef::Name(php_parser::ast::Name {
                                kind: php_parser::ast::NameKind::FullyQualified,
                                name: name.strip_prefix(b"\\").unwrap_or(name).to_vec(),
                                span: x.span,
                            }))
                        }
                        None => None,
                    },
                    php_parser::ast::ClassRef::Name(_) => None,
                };
                let class = named.as_ref().unwrap_or(class);
                let php_parser::ast::ClassRef::Name(n) = class else {
                    // `$obj::NAME` (`zend_compile_class_ref`: the class
                    // fetched, `ZEND_FETCH_CLASS`), the name a literal, two
                    // cache slots.
                    let ClassNode::Var(class_var) = self.compile_class_ref(class)? else {
                        return Err(unsup());
                    };
                    self.line = cn.span.line;
                    let at = self.get_next_op(op::FETCH_CLASS_CONSTANT);
                    let clit = self.add_literal(Value::Str(ZStr::from(&cn.name[..])));
                    let slot = self.alloc_kept_slots(4);
                    let result = self.get_temporary_variable();
                    let o = &mut self.ops[at];
                    (o.op1_type, o.op1) = (crate::zend_op::IS_VAR, class_var);
                    (o.op2_type, o.op2) = (IS_CONST, clit);
                    (o.result_type, o.result) = (IS_TMP_VAR, result);
                    o.extended_value = slot;
                    return Ok(Znode::Tmp(result));
                };
                // The class's own constant, declared before (`self::`, its
                // name): substituted (`zend_try_ct_eval_class_const`).
                if self.refers_to_active_class(n) {
                    if let Some(v) = self.active_class_const(&cn.name) {
                        return Ok(Znode::Const(v));
                    }
                }
                // `self::`, `parent::`, `static::` (`zend_compile_class_ref`:
                // an unused `op1` holding the fetch type and
                // `ZEND_FETCH_CLASS_EXCEPTION`), the name a literal, two
                // cache slots.
                if n.kind == php_parser::ast::NameKind::Unqualified {
                    let ft = if n.name.eq_ignore_ascii_case(b"self") {
                        Some(ZEND_FETCH_CLASS_SELF)
                    } else if n.name.eq_ignore_ascii_case(b"parent") {
                        Some(ZEND_FETCH_CLASS_PARENT)
                    } else if n.name.eq_ignore_ascii_case(b"static") {
                        Some(ZEND_FETCH_CLASS_STATIC)
                    } else {
                        None
                    };
                    if let Some(ft) = ft {
                        self.line = cn.span.line;
                        let at = self.get_next_op(op::FETCH_CLASS_CONSTANT);
                        let clit = self.add_literal(Value::Str(ZStr::from(&cn.name[..])));
                        let slot = self.alloc_kept_slots(4);
                        let r = self.get_temporary_variable();
                        let o = &mut self.ops[at];
                        (o.op1_type, o.op1) = (IS_UNUSED, ft | ZEND_FETCH_CLASS_EXCEPTION);
                        (o.op2_type, o.op2) = (IS_CONST, clit);
                        (o.result_type, o.result) = (IS_TMP_VAR, r);
                        o.extended_value = slot;
                        return Ok(Znode::Tmp(r));
                    }
                }
                let name = self.plain_class_name(n)?;
                let lc = name.to_ascii_lowercase();
                // Another class's, in `CG(class_table)` (not while opcache
                // compiles the file: `ZEND_COMPILE_NO_CONSTANT_SUBSTITUTION`,
                // which leaves `class_const` unset).
                if let Some(v) = self
                    .class_const
                    .as_ref()
                    .and_then(|f| (f.0)(&lc, &cn.name, e.span.start))
                {
                    return Ok(Znode::Const(v));
                }
                self.line = cn.span.line;
                let at = self.get_next_op(op::FETCH_CLASS_CONSTANT);
                let lit = self.add_literal(Value::Str(ZStr::from(&name[..])));
                self.add_literal(Value::Str(ZStr::from(lc)));
                let clit = self.add_literal(Value::Str(ZStr::from(&cn.name[..])));
                let slot = self.alloc_kept_slots(4);
                let r = self.get_temporary_variable();
                let o = &mut self.ops[at];
                (o.op1_type, o.op1) = (IS_CONST, lit);
                (o.op2_type, o.op2) = (IS_CONST, clit);
                (o.result_type, o.result) = (IS_TMP_VAR, r);
                o.extended_value = slot;
                Ok(Znode::Tmp(r))
            }
            ExprKind::ClassConst {
                class,
                name: php_parser::ast::MemberName::Expr(x),
            } => {
                // `zend_compile_class_const` with the name an expression
                // (`A::{$n}`). A constant string is the name as written
                // (`zend_eval_const_expr` of the name).
                if let Some(s) = self
                    .eval_const_expr(x)
                    .as_ref()
                    .and_then(Value::as_str)
                    .cloned()
                {
                    let named = Expr::new(
                        ExprKind::ClassConst {
                            class: class.clone(),
                            name: php_parser::ast::MemberName::Ident(php_parser::ast::Ident::new(
                                s.as_bytes(),
                                x.span,
                            )),
                        },
                        e.span,
                    );
                    return self.compile_expr_inner(&named);
                }
                // The class reference (`zend_compile_class_ref`), the name's
                // value, then `ZEND_FETCH_CLASS_CONSTANT` with the name as
                // `op2`, which the handler requires to be a string. (A
                // constant that is no string goes there in a temporary, for
                // the same error.)
                if self.const_expr {
                    if let php_parser::ast::ClassRef::Expr(ce) = &**class {
                        if let Some(v) = self.eval_const_expr(ce) {
                            if v.as_str().is_none() {
                                return Err(cerr(
                                    "Class name must be a valid object or a string",
                                    e.span.line,
                                ));
                            }
                        }
                    }
                }
                let class_node = self.compile_class_ref(class)?;
                let name = match self.compile_expr(x)? {
                    n @ Znode::Const(_) => self.emit_op(op::QM_ASSIGN, n, Znode::Unused, true).1,
                    n => n,
                };
                // (On the line the name's compile left: `zend_compile_class_const`.)
                let (at, r) = self.emit_op(op::FETCH_CLASS_CONSTANT, Znode::Unused, name, true);
                // `zend_set_class_name_op1`; two cache slots with a named
                // class.
                let (op1, slot) = match class_node {
                    ClassNode::Name(n) => {
                        let lit = self.add_literal(Value::Str(ZStr::from(&n[..])));
                        self.add_literal(Value::Str(ZStr::from(n.to_ascii_lowercase())));
                        let slot = self.alloc_cache_slot();
                        self.alloc_cache_slot();
                        ((IS_CONST, lit), slot)
                    }
                    ClassNode::Fetch(t) => ((IS_UNUSED, t | ZEND_FETCH_CLASS_EXCEPTION), 0),
                    ClassNode::Var(v) => ((crate::zend_op::IS_VAR, v), 0),
                };
                let o = &mut self.ops[at];
                (o.op1_type, o.op1) = op1;
                o.extended_value = slot;
                Ok(r)
            }
            ExprKind::Instanceof { expr, class } => {
                // `zend_compile_instanceof` with a named class (the name and
                // its lower case as literals, a cache slot).
                let fetch_type = match &**class {
                    php_parser::ast::ClassRef::Name(n)
                        if n.kind == php_parser::ast::NameKind::Unqualified =>
                    {
                        if n.name.eq_ignore_ascii_case(b"self") {
                            Some(ZEND_FETCH_CLASS_SELF)
                        } else if n.name.eq_ignore_ascii_case(b"parent") {
                            Some(ZEND_FETCH_CLASS_PARENT)
                        } else if n.name.eq_ignore_ascii_case(b"static") {
                            Some(ZEND_FETCH_CLASS_STATIC)
                        } else {
                            None
                        }
                    }
                    _ => None,
                };
                let dynamic = matches!(&**class, php_parser::ast::ClassRef::Expr(_));
                if fetch_type.is_some() || dynamic {
                    // `self`/`parent`/`static` (an unused `op2` holding the
                    // fetch type), or a class expression (`ZEND_FETCH_CLASS`
                    // into a `VAR`), fetched without autoloading, silently
                    // (`ZEND_FETCH_CLASS_NO_AUTOLOAD | ZEND_FETCH_CLASS_EXCEPTION
                    // | ZEND_FETCH_CLASS_SILENT`): a missing class is no
                    // instance's.
                    const FLAGS: u32 = ZEND_FETCH_CLASS_NO_AUTOLOAD
                        | ZEND_FETCH_CLASS_EXCEPTION
                        | ZEND_FETCH_CLASS_SILENT;
                    let obj = self.compile_expr(expr)?;
                    if matches!(obj, Znode::Const(_)) {
                        return Ok(Znode::Const(Value::Bool(false)));
                    }
                    let mut name = None;
                    let op2 = match fetch_type {
                        Some(ft) => {
                            if self.class_lc.is_none() && !self.in_closure {
                                return Err(unsup());
                            }
                            (IS_UNUSED, ft | FLAGS)
                        }
                        None => {
                            match self.compile_class_ref_flags(class, FLAGS)? {
                                ClassNode::Var(v) => (crate::zend_op::IS_VAR, v),
                                ClassNode::Fetch(ft) => (IS_UNUSED, ft | FLAGS),
                                // (A constant naming a class,
                                // `$x instanceof (self::class)`.)
                                ClassNode::Name(n) => {
                                    name = Some(n);
                                    (IS_CONST, 0)
                                }
                            }
                        }
                    };
                    // (On the line the class reference's compile left.)
                    let (at, r) = self.emit_op(op::INSTANCEOF, obj, Znode::Unused, true);
                    if let Some(name) = name {
                        self.set_instanceof_name(at, &name);
                    } else {
                        let o = &mut self.ops[at];
                        (o.op2_type, o.op2) = op2;
                    }
                    return Ok(r);
                }
                let php_parser::ast::ClassRef::Name(n) = &**class else {
                    return Err(unsup());
                };
                let name = self.plain_class_name(n)?;
                let obj = self.compile_expr(expr)?;
                if matches!(obj, Znode::Const(_)) {
                    // A literal is an instance of nothing
                    // (`zend_compile_instanceof`).
                    return Ok(Znode::Const(Value::Bool(false)));
                }
                // (On the line the object's compile left.)
                let (at, r) = self.emit_op(op::INSTANCEOF, obj, Znode::Unused, true);
                self.set_instanceof_name(at, &name);
                Ok(r)
            }
            ExprKind::Conditional {
                cond,
                then: None,
                else_,
                ..
            } => {
                // `zend_compile_shorthand_conditional` (`?:`). (A nested
                // `a ?: b ?: c` is harmless; the unparenthesized mixes that
                // are compile errors are the old compiler's.)
                let c = self.compile_expr(cond)?;
                let opnum = self.ops.len();
                self.line = e.span.line;
                let (_, result) = self.emit_op(op::JMP_SET, c, Znode::Unused, true);
                let f = self.compile_expr(else_)?;
                let (at, _) = self.emit_op(op::QM_ASSIGN, f, Znode::Unused, false);
                let Znode::Tmp(t) = result else {
                    unreachable!("a temporary")
                };
                (self.ops[at].result_type, self.ops[at].result) = (IS_TMP_VAR, t);
                self.update_jump_target_to_next(opnum);
                Ok(result)
            }
            ExprKind::Silence(inner) => {
                // `zend_compile_silence`.
                self.line = e.span.line;
                let (_, silence) =
                    self.emit_op(op::BEGIN_SILENCE, Znode::Unused, Znode::Unused, true);
                let r = match &inner.kind {
                    // `@$var` (`zend_compile_simple_var_no_cv`): fetched by
                    // name with `ZEND_FETCH_R`, so that its "Undefined
                    // variable" is raised inside the silenced region (a
                    // compiled variable is read by the op that uses it,
                    // after `ZEND_END_SILENCE`).
                    ExprKind::Var(VarName::Name(n))
                        if &*n.name != b"this" && &*n.name != b"GLOBALS" =>
                    {
                        let ext = if is_auto_global(&n.name) {
                            ZEND_FETCH_GLOBAL
                        } else {
                            ZEND_FETCH_LOCAL
                        };
                        let name = Znode::Const(Value::Str(ZStr::from(&n.name[..])));
                        self.compile_var_fetch(name, ext, false, inner.span.line)
                    }
                    // (`@$this`, `@$GLOBALS`, `@$$name`: not ported yet.)
                    ExprKind::Var(_) => return Err(unsup()),
                    _ => self.compile_expr(inner)?,
                };
                self.line = e.span.line;
                self.emit_op(op::END_SILENCE, silence, Znode::Unused, false);
                Ok(r)
            }
            ExprKind::New { class, args } => self.compile_new(class, args, e.span.line),
            ExprKind::StaticCall {
                class,
                name: php_parser::ast::MemberName::Ident(m),
                args,
            } => {
                let fa = std::mem::take(&mut self.func_arg);
                self.send_arg = false;
                let php_parser::ast::ClassRef::Name(n) = &**class else {
                    // `parent::$prop::get()` in a hook.
                    if let Some((prop, set)) = parent_hook_call_of(class, &m.name) {
                        let r = self.compile_parent_hook_call(prop, set, args, m.span.line)?;
                        return Ok(self.call_result_for(r, fa));
                    }
                    let r =
                        self.compile_dynamic_class_static_call(class, &m.name, args, m.span.line)?;
                    return Ok(self.call_result_for(r, fa));
                };
                let r = self.compile_static_call(n, &m.name, args, m.span.line)?;
                Ok(self.call_result_for(r, fa))
            }
            ExprKind::MethodCall {
                object,
                name,
                args,
                nullsafe,
            } => {
                let fa = std::mem::take(&mut self.func_arg);
                self.send_arg = false;
                let r = self.compile_method_call(object, name, args, *nullsafe)?;
                Ok(self.call_result_for(r, fa))
            }
            ExprKind::StaticCall {
                class,
                name: php_parser::ast::MemberName::Expr(m),
                args,
            } => {
                let fa = std::mem::take(&mut self.func_arg);
                self.send_arg = false;
                let r = self.compile_static_call_dynamic_name(class, m, args, e.span.line)?;
                Ok(self.call_result_for(r, fa))
            }
            ExprKind::Throw(v) => {
                // `zend_compile_throw` as an expression
                // (`ZEND_THROW_IS_EXPR`), its value `true`.
                let n = self.compile_expr(v)?;
                // (`zend_ast_create_1` gives the operand's line: keep the
                // line compiling the operand left, no reset.)
                let (at, _) = self.emit_op(op::THROW, n, Znode::Unused, false);
                self.ops[at].extended_value = 1;
                Ok(Znode::Const(Value::Bool(true)))
            }
            ExprKind::MagicConst(m) => match self.ct_eval_magic_const(*m, e.span.line) {
                Some(v) => Ok(Znode::Const(v)),
                // `zend_compile_magic_const`: a trait's `__CLASS__`,
                // `ZEND_FETCH_CLASS_NAME` of `self`.
                None if *m == php_parser::ast::MagicConst::Class && self.in_trait => {
                    self.line = e.span.line;
                    let (at, r) =
                        self.emit_op(op::FETCH_CLASS_NAME, Znode::Unused, Znode::Unused, true);
                    self.ops[at].op1 = ZEND_FETCH_CLASS_SELF;
                    Ok(r)
                }
                None => Err(unsup()),
            },
            ExprKind::Include { kind, expr } => {
                // `zend_compile_include_or_eval` (in a function, the include
                // runs on its symbol table).
                use php_parser::ast::IncludeKind as K;
                let n = self.compile_expr(expr)?;
                // `zend_ast_create_1` takes the operand's line (a
                // multi-line `eval(\n$code)` reports the operand's).
                self.line = expr.span.line;
                let (at, r) = self.emit_op(op::INCLUDE_OR_EVAL, n, Znode::Unused, true);
                self.ops[at].extended_value = match kind {
                    K::Eval => 1,
                    K::Include => 2,
                    K::IncludeOnce => 4,
                    K::Require => 8,
                    K::RequireOnce => 16,
                };
                Ok(r)
            }
            // (A closure's attributes are its declaration's: the body is the
            // old unit's, and a call of it is a dynamic one.)
            ExprKind::Closure(c) => {
                let explicit: Vec<(&[u8], bool)> = c
                    .uses
                    .iter()
                    .map(|u| (&u.name.name[..], u.by_ref))
                    .collect();
                self.compile_lambda(
                    c.span.start,
                    c.is_static && c.uses.is_empty(),
                    Some(&explicit),
                    e.span.line,
                    LambdaAst::Closure(c),
                )
            }
            ExprKind::ArrowFn(a) => self.compile_lambda(
                a.span.start,
                a.is_static,
                None,
                e.span.line,
                LambdaAst::Arrow(a),
            ),
            ExprKind::Match { subject, arms } => self.compile_match(subject, arms),
            ExprKind::Print(expr) => {
                // `zend_compile_print`: an `ECHO` flagged as `print`, its
                // value 1.
                let n = self.compile_expr(expr)?;
                // (`zend_ast_create_1` gives the operand's line: keep the
                // line compiling the operand left, no reset.)
                let (at, _) = self.emit_op(op::ECHO, n, Znode::Unused, false);
                self.ops[at].extended_value = 1;
                Ok(Znode::Const(Value::Int(1)))
            }
            ExprKind::Unary {
                op: php_parser::ast::UnaryOp::BitNot,
                expr,
            } => {
                // `zend_compile_unary_op` of `~`: a constant folded unless
                // `zend_unary_op_produces_error` (`zend_try_ct_eval_unary_op`).
                let n = self.compile_expr(expr)?;
                if let Znode::Const(v) = &n {
                    if let Some(r) = ct_eval_bw_not(v) {
                        return Ok(Znode::Const(r));
                    }
                }
                // (`zend_ast_create_1` gives the operand's line: keep the
                // line compiling the operand left, no reset.)
                Ok(self.emit_op(op::BW_NOT, n, Znode::Unused, true).1)
            }
            ExprKind::Dim { .. } | ExprKind::Prop { .. } => self.compile_dim(e, op::FETCH_DIM_R),
            ExprKind::Array { items, syntax } => {
                if *syntax == php_parser::ast::ArraySyntax::List {
                    return Err(unsup());
                }
                self.compile_array(items, e.span.line)
            }
            ExprKind::AssignOp {
                op: BinaryOp::Coalesce,
                target,
                value,
            } => self.compile_assign_coalesce(target, value, e.span.line),
            ExprKind::AssignOp {
                op: bop,
                target,
                value,
            } => {
                // `zend_compile_compound_assign` of a compiled variable.
                let opcode = match bop {
                    BinaryOp::Add => op::ADD,
                    BinaryOp::Sub => op::SUB,
                    BinaryOp::Mul => op::MUL,
                    BinaryOp::Div => op::DIV,
                    BinaryOp::Mod => op::MOD,
                    BinaryOp::Pow => op::POW,
                    BinaryOp::Concat => op::CONCAT,
                    BinaryOp::ShiftLeft => op::SL,
                    BinaryOp::ShiftRight => op::SR,
                    BinaryOp::BitOr => op::BW_OR,
                    BinaryOp::BitAnd => op::BW_AND,
                    BinaryOp::BitXor => op::BW_XOR,
                    _ => return Err(unsup()),
                };
                // `$GLOBALS[name] op= ...` (as a variable, `is_global_var_fetch`)
                // and an auto global: the variable fetched for `BP_VAR_RW`
                // (delayed), the value, `ZEND_ASSIGN_OP` on the fetch's `VAR`.
                if is_global_var_fetch(target) || is_var_by_name(target) {
                    let mut delayed = Vec::new();
                    let var = self.delayed_compile_var_w(target, &mut delayed, FETCH_RW)?;
                    let expr = self.compile_expr(value)?;
                    self.emit_delayed_w(delayed);
                    // (No reset: the op is on the line the value left.)
                    let (at, r) = self.emit_op(op::ASSIGN_OP, var, expr, true);
                    self.ops[at].extended_value = u32::from(opcode);
                    return Ok(r);
                }
                match &target.kind {
                    ExprKind::StaticProp { class, name, .. } => {
                        // `ZEND_ASSIGN_STATIC_PROP_OP`, its cache slot in the
                        // `OP_DATA`.
                        let at = self.compile_static_prop_delayed(class, name)?;
                        let r = self.get_temporary_variable();
                        let expr = self.compile_expr(value)?;
                        let o = self.emit_delayed_static_prop(at, op::ASSIGN_STATIC_PROP_OP);
                        let cache_slot = self.ops[o].extended_value;
                        self.ops[o].extended_value = u32::from(opcode);
                        (self.ops[o].result_type, self.ops[o].result) = (IS_TMP_VAR, r);
                        let (d, _) = self.emit_op(op::OP_DATA, expr, Znode::Unused, false);
                        self.ops[d].extended_value = cache_slot;
                        return Ok(Znode::Tmp(r));
                    }
                    ExprKind::Dim { base, index } => {
                        return self.compile_compound_assign_dim(
                            base,
                            index.as_deref(),
                            value,
                            opcode,
                        );
                    }
                    ExprKind::Prop {
                        object,
                        name,
                        nullsafe: false,
                    } => {
                        return self.compile_compound_assign_obj(object, name, value, opcode);
                    }
                    _ => {}
                }
                let ExprKind::Var(VarName::Name(n)) = &target.kind else {
                    return Err(unsup());
                };
                if !is_simple_cv(&n.name) {
                    return Err(unsup());
                }
                let var = Znode::Cv(self.lookup_cv(&n.name));
                let expr = self.compile_expr(value)?;
                // (`zend_compile_compound_assign` does not reset the line:
                // the op is on the one the value's compile left.)
                let (at, r) = self.emit_op(op::ASSIGN_OP, var, expr, true);
                self.ops[at].extended_value = u32::from(opcode);
                Ok(r)
            }
            ExprKind::Binary {
                op: BinaryOp::Coalesce,
                left,
                right,
            } => {
                // `zend_compile_coalesce` (the left side read for
                // `BP_VAR_IS`: an undefined variable is not warned about).
                let expr = match &left.kind {
                    ExprKind::Dim { .. } | ExprKind::Prop { .. } => {
                        // (`zend_compile_var`: a nullsafe chain's
                        // `ZEND_JMP_NULL`s land on the `ZEND_COALESCE`.)
                        let checkpoint = self.sc_jumps.len();
                        let n = self.compile_dim(left, op::FETCH_DIM_IS)?;
                        self.short_circuiting_commit(checkpoint, &n, 0);
                        n
                    }
                    // `zend_compile_static_prop` for `BP_VAR_IS`: an
                    // undeclared or uninitialized property reads as null.
                    ExprKind::StaticProp { class, name, .. } => {
                        let at = self.compile_static_prop(class, name, op::FETCH_STATIC_PROP_IS)?;
                        let r = self.get_temporary_variable();
                        (self.ops[at].result_type, self.ops[at].result) = (IS_TMP_VAR, r);
                        Znode::Tmp(r)
                    }
                    // `zend_compile_simple_var_no_cv` for `BP_VAR_IS`:
                    // `ZEND_FETCH_IS`, of `$$name` and of an auto global
                    // (`$_SESSION` before a session starts is undefined).
                    ExprKind::Var(VarName::Expr(name)) => {
                        let (n, ext) = self.compile_var_name(name)?;
                        self.compile_var_fetch(n, ext, true, left.span.line)
                    }
                    ExprKind::Var(VarName::Name(n)) if is_auto_global(&n.name) => self
                        .compile_global_fetch(
                            Znode::Const(Value::Str(ZStr::from(&n.name[..]))),
                            true,
                            left.span.line,
                        ),
                    _ => self.compile_expr(left)?,
                };
                let opnum = self.ops.len();
                self.line = e.span.line;
                let (_, result) = self.emit_op(op::COALESCE, expr, Znode::Unused, true);
                let default = self.compile_expr(right)?;
                let (at, _) = self.emit_op(op::QM_ASSIGN, default, Znode::Unused, false);
                let Znode::Tmp(t) = result else {
                    unreachable!("a temporary")
                };
                (self.ops[at].result_type, self.ops[at].result) = (IS_TMP_VAR, t);
                self.update_jump_target_to_next(opnum);
                Ok(result)
            }
            ExprKind::Binary {
                op: bop,
                left,
                right,
            } => {
                // `zend_compile_binary_op`.
                // (`>` and `>=`: `zend_compile_greater`, the operands
                // swapped onto `<` and `<=`.)
                let (opcode, swap) = binary_opcode(*bop).ok_or_else(|| unsup())?;
                let l = self.compile_expr(left)?;
                let r = self.compile_expr(right)?;
                let (l, r) = if swap { (r, l) } else { (l, r) };
                if let (Znode::Const(a), Znode::Const(b)) = (&l, &r) {
                    // `zend_try_ct_eval_binary_op`; what it leaves (an
                    // operation that warns or throws) runs.
                    if let Some(v) = self.try_ct_eval_binary_op(opcode, a, b) {
                        return Ok(Znode::Const(v));
                    }
                }
                // `ZEND_CONCAT`'s constant operands made strings once both
                // are compiled, the left first: an array by a `ZEND_CAST`
                // (its "Array to string conversion" at run time), anything
                // else now (`convert_to_string`: a float's text at the
                // compile-time `precision`, a NAN's warning raised now).
                let (l, r) = if opcode == op::CONCAT {
                    let cast = |c: &mut Self, n: Znode| match n {
                        Znode::Const(v) if v.ty() == php_runtime::value::ty::ARRAY => {
                            let (at, t) = c.emit_op(op::CAST, Znode::Const(v), Znode::Unused, true);
                            c.ops[at].extended_value = u32::from(php_runtime::value::ty::STRING);
                            t
                        }
                        Znode::Const(v) => match c.ct_to_zstr(&v) {
                            Some(s) => Znode::Const(Value::Str(s)),
                            None => Znode::Const(v),
                        },
                        n => n,
                    };
                    let l = cast(self, l);
                    let r = cast(self, r);
                    (l, r)
                } else {
                    (l, r)
                };
                // `$x === null`, `false` or `true`, on either side, is a
                // question about the type alone (`ZEND_TYPE_CHECK`).
                if matches!(opcode, op::IS_IDENTICAL | op::IS_NOT_IDENTICAL) {
                    let (constant, other) = if matches!(l, Znode::Const(_)) {
                        (&l, &r)
                    } else {
                        (&r, &l)
                    };
                    if let Znode::Const(v) = constant {
                        use php_runtime::value::ty;
                        if matches!(v.ty(), ty::NULL | ty::FALSE | ty::TRUE) {
                            let of_type = 1 << v.ty();
                            let other = other.clone();
                            let (at, result) =
                                self.emit_op(op::TYPE_CHECK, other, Znode::Unused, true);
                            self.ops[at].extended_value = if opcode == op::IS_IDENTICAL {
                                of_type
                            } else {
                                MAY_BE_ANY - of_type
                            };
                            return Ok(result);
                        }
                    }
                }
                // (The op's line is the one its operands left in
                // `CG(zend_lineno)`: the right operand's last.)
                Ok(self.emit_op(opcode, l, r, true).1)
            }
            ExprKind::IncDec { op: incdec, var } => {
                // `zend_compile_pre_incdec` / `zend_compile_post_incdec` of
                // a simple variable, or of an element (`zend_compile_var` for
                // `BP_VAR_RW`: the `ZEND_FETCH_DIM_RW`s, the last marked
                // `ZEND_FETCH_DIM_INCDEC`, then the op on its result).
                // The node's line is its child's, the variable's (not the
                // `++` before it), and `zend_compile_var_inner` starts there;
                // the op is emitted on the line the variable's compile left.
                self.line = var.span.line;
                let v = match &var.kind {
                    ExprKind::Var(VarName::Name(n)) if is_simple_cv(&n.name) => {
                        Znode::Cv(self.lookup_cv(&n.name))
                    }
                    // (An auto global, `$GLOBALS[name]`: `ZEND_FETCH_RW` with
                    // `ZEND_FETCH_GLOBAL`, not marked.)
                    ExprKind::Dim { .. } | ExprKind::Var(_) if !is_globals_fetch(var) => {
                        let mut delayed = Vec::new();
                        let v = self.delayed_compile_var_w(var, &mut delayed, FETCH_RW)?;
                        if let Some(d) = delayed.last_mut().filter(|d| d.opcode == op::FETCH_DIM_RW)
                        {
                            d.ext = ZEND_FETCH_DIM_INCDEC;
                        }
                        self.emit_delayed_w(delayed);
                        v
                    }
                    // `A::$p++`: `zend_compile_static_prop(BP_VAR_RW)` made
                    // `ZEND_PRE_INC_STATIC_PROP` and its kin.
                    ExprKind::StaticProp { class, name, .. } => {
                        let opcode = match incdec {
                            IncDecOp::PreInc => op::PRE_INC_STATIC_PROP,
                            IncDecOp::PreDec => op::PRE_DEC_STATIC_PROP,
                            IncDecOp::PostInc => op::POST_INC_STATIC_PROP,
                            IncDecOp::PostDec => op::POST_DEC_STATIC_PROP,
                        };
                        let at = self.compile_static_prop(class, name, opcode)?;
                        let r = self.get_temporary_variable();
                        (self.ops[at].result_type, self.ops[at].result) = (IS_TMP_VAR, r);
                        return Ok(Znode::Tmp(r));
                    }
                    // `$o->p++`, `$o->$name++`: `zend_compile_prop(BP_VAR_RW)`,
                    // its `ZEND_FETCH_OBJ_RW` made `ZEND_PRE_INC_OBJ` and its
                    // kin, the result a temporary.
                    ExprKind::Prop {
                        nullsafe: false, ..
                    } => {
                        let mut delayed = Vec::new();
                        self.delayed_compile_var_w(var, &mut delayed, FETCH_RW)?;
                        self.emit_delayed_w(delayed);
                        let last = self.ops.len() - 1;
                        let o = &mut self.ops[last];
                        if o.opcode != op::FETCH_OBJ_RW {
                            return Err(unsup());
                        }
                        o.opcode = match incdec {
                            IncDecOp::PreInc => op::PRE_INC_OBJ,
                            IncDecOp::PreDec => op::PRE_DEC_OBJ,
                            IncDecOp::PostInc => op::POST_INC_OBJ,
                            IncDecOp::PostDec => op::POST_DEC_OBJ,
                        };
                        o.result_type = IS_TMP_VAR;
                        return Ok(Znode::Tmp(o.result));
                    }
                    _ => return Err(unsup()),
                };
                let opcode = match incdec {
                    IncDecOp::PreInc => op::PRE_INC,
                    IncDecOp::PreDec => op::PRE_DEC,
                    IncDecOp::PostInc => op::POST_INC,
                    IncDecOp::PostDec => op::POST_DEC,
                };
                Ok(self.emit_op(opcode, v, Znode::Unused, true).1)
            }
            ExprKind::Unary {
                op: php_parser::ast::UnaryOp::Not,
                expr,
            } => {
                // `zend_compile_unary_op` of `!` (constant operands are
                // folded: not ported yet).
                let n = self.compile_expr(expr)?;
                // `zend_try_ct_eval_unary_op` (not of a double:
                // `zend_unary_op_produces_error`, `ZEND_BOOL_NOT` warns of a
                // NAN).
                if let Znode::Const(v) = &n {
                    if v.ty() != php_runtime::ty::DOUBLE {
                        return const_is_true(v)
                            .map(|t| Znode::Const(Value::Bool(!t)))
                            .ok_or_else(|| unsup());
                    }
                }
                // (`zend_ast_create_1` gives the operand's line: keep the
                // line compiling the operand left, no reset.)
                Ok(self.emit_op(op::BOOL_NOT, n, Znode::Unused, true).1)
            }
            ExprKind::Unary {
                op: uop @ (php_parser::ast::UnaryOp::Minus | php_parser::ast::UnaryOp::Plus),
                expr,
            } => {
                // `zend_compile_unary_pm`: a constant folded as `MUL` by ±1
                // folds it (`zend_try_ct_eval_unary_pm`), else `MUL` by ±1.
                let sign: i64 = if matches!(uop, php_parser::ast::UnaryOp::Minus) {
                    -1
                } else {
                    1
                };
                let n = self.compile_expr(expr)?;
                if let Znode::Const(v) = &n {
                    // (What it leaves, a string that is not numeric among
                    // them, is multiplied at run time, where it warns or
                    // throws.)
                    if let Some(r) = self.try_ct_eval_binary_op(op::MUL, v, &Value::Int(sign)) {
                        return Ok(Znode::Const(r));
                    }
                }
                // (`zend_ast_create_1` gives the operand's line: keep the
                // line compiling the operand left, no reset.)
                Ok(self.emit_unary_pm(n, sign))
            }
            ExprKind::Cast { kind, expr } => {
                // `zend_compile_cast`.
                use php_parser::ast::CastKind;
                let n = self.compile_expr(expr)?;
                // (`zend_ast_create_1` gives the operand's line: keep the
                // line compiling the operand left, no reset.)
                let ty = match kind {
                    CastKind::Bool => return Ok(self.emit_op(op::BOOL, n, Znode::Unused, true).1),
                    CastKind::Int => 4,
                    CastKind::Float => 5,
                    CastKind::String => 6,
                    CastKind::Array => 7,
                    CastKind::Object => 8,
                    // A compile error in C.
                    CastKind::Unset => return Err(unsup()),
                };
                let (at, r) = self.emit_op(op::CAST, n, Znode::Unused, true);
                self.ops[at].extended_value = ty;
                Ok(r)
            }
            ExprKind::Conditional {
                cond,
                then: Some(then),
                else_,
                ..
            } => {
                // `zend_compile_conditional` (an unparenthesized nested
                // ternary is a compile error: the old compiler's).
                let c = self.compile_expr(cond)?;
                let opnum_jmpz = self.emit_cond_jump(op::JMPZ, c, 0);
                let t = self.compile_expr(then)?;
                let (_, r) = self.emit_op(op::QM_ASSIGN, t, Znode::Unused, true);
                let opnum_jmp = self.emit_jump(0);
                self.update_jump_target_to_next(opnum_jmpz);
                let f = self.compile_expr(else_)?;
                let (at, _) = self.emit_op(op::QM_ASSIGN, f, Znode::Unused, false);
                let Znode::Tmp(rt) = r else {
                    unreachable!("a temporary result")
                };
                let o = &mut self.ops[at];
                (o.result_type, o.result) = (IS_TMP_VAR, rt);
                self.update_jump_target_to_next(opnum_jmp);
                Ok(r)
            }
            ExprKind::Yield { key, value } => {
                // `zend_compile_yield`: in a generator declared by
                // reference a variable is fetched for writing
                // (`zend_compile_var(BP_VAR_W, by_ref)`), and a call's
                // result is marked (`ZEND_RETURNS_FUNCTION`).
                if !self.is_generator {
                    return Err(cerr(
                        "The \"yield\" expression can only be used inside a function",
                        e.span.line,
                    ));
                }
                let k = match key {
                    Some(k) => self.compile_expr(k)?,
                    None => Znode::Unused,
                };
                let mut returns_function = false;
                let v = match value {
                    Some(v) if self.returns_ref => {
                        if crate::compiler::contains_nullsafe(v) {
                            return Err(cerr(
                                "Cannot take reference of a nullsafe chain",
                                v.span.line,
                            ));
                        }
                        match &v.kind {
                            ExprKind::Var(VarName::Name(n)) if is_simple_cv(&n.name) => {
                                Znode::Cv(self.lookup_cv(&n.name))
                            }
                            // (A nullsafe chain is a compile error: the old
                            // compiler's.)
                            ExprKind::Dim { .. }
                            | ExprKind::Var(_)
                            | ExprKind::StaticProp { .. }
                            | ExprKind::Prop {
                                nullsafe: false, ..
                            } => match self.compile_send_ref_var(v)? {
                                Some(n) => n,
                                None => self.compile_expr(v)?,
                            },
                            ExprKind::Call { .. }
                            | ExprKind::MethodCall { .. }
                            | ExprKind::StaticCall { .. } => {
                                // The call's result a `VAR` (`BP_VAR_W`), a frameless call's a
                                // `TMP` (C takes the frameless form here, unlike for `=&`).
                                self.func_arg = true;
                                self.send_arg = true;
                                let r = self.compile_expr(v);
                                self.func_arg = false;
                                self.send_arg = false;
                                returns_function = true;
                                r?
                            }
                            _ => self.compile_expr(v)?,
                        }
                    }
                    Some(v) => self.compile_expr(v)?,
                    None => Znode::Unused,
                };
                // (`zend_ast_create_1` gives the operand's line: keep the
                // line compiling the operand left, no reset.)
                let (at, r) = self.emit_op(op::YIELD, v, k, true);
                if returns_function {
                    self.ops[at].extended_value = ZEND_RETURNS_FUNCTION;
                }
                Ok(r)
            }
            ExprKind::YieldFrom(inner) => {
                if !self.is_generator {
                    return Err(cerr(
                        "The \"yield from\" expression can only be used inside a function",
                        e.span.line,
                    ));
                }
                if self.returns_ref {
                    return Err(cerr(
                        "Cannot use \"yield from\" inside a by-reference generator",
                        e.span.line,
                    ));
                }
                let n = self.compile_expr(inner)?;
                // (`zend_ast_create_1` gives the operand's line: keep the
                // line compiling the operand left, no reset.)
                Ok(self.emit_op(op::YIELD_FROM, n, Znode::Unused, true).1)
            }
            ExprKind::VoidCast(inner) => {
                // `zend_compile_void_cast`: a temporary result freed
                // (`ZEND_FREE_VOID_CAST`: a `#[\NoDiscard]` call's result is
                // then used).
                let n = self.compile_expr(inner)?;
                if matches!(n, Znode::Tmp(_) | Znode::Var(_)) {
                    let (at, _) = self.emit_op(op::FREE, n, Znode::Unused, false);
                    self.ops[at].extended_value = 1 << 2;
                }
                Ok(Znode::Unused)
            }
            ExprKind::StaticProp { class, name, .. } => {
                // `zend_compile_static_prop` for `BP_VAR_R`.
                let at = self.compile_static_prop(class, name, op::FETCH_STATIC_PROP_R)?;
                let r = self.get_temporary_variable();
                (self.ops[at].result_type, self.ops[at].result) = (IS_TMP_VAR, r);
                Ok(Znode::Tmp(r))
            }
            ExprKind::Call { callee, args } => {
                let fa = std::mem::take(&mut self.func_arg);
                let send = std::mem::take(&mut self.send_arg);
                self.call_fa = fa;
                self.call_send = fa && send;
                let r = self.compile_call(callee, args)?;
                Ok(self.call_result_for(r, fa))
            }
            // `zend_compile_shell_exec`: `\shell_exec("...")` (the
            // operator's deprecation is the old compiler's).
            ExprKind::ShellExec(parts) => {
                use php_parser::ast::{Arg, ArgKind, ArgList, Callee, InterpPart, Name, NameKind};
                // (No variable part: `zend_compile_shell_exec`'s argument a
                // string literal, `ZEND_AST_ZVAL`.)
                let literal: Option<Vec<u8>> = parts.iter().try_fold(Vec::new(), |mut acc, p| {
                    if let InterpPart::Literal(b, _) = p {
                        acc.extend_from_slice(b);
                        Some(acc)
                    } else {
                        None
                    }
                });
                let cmd = match literal {
                    Some(b) => Expr::new(ExprKind::String(b), e.span),
                    None => Expr::new(ExprKind::Interpolated(parts.clone()), e.span),
                };
                let call = Expr::new(
                    ExprKind::Call {
                        callee: Box::new(Callee::Name(Name {
                            kind: NameKind::FullyQualified,
                            name: b"shell_exec".to_vec(),
                            span: e.span,
                        })),
                        args: Box::new(ArgList {
                            args: vec![Arg {
                                kind: ArgKind::Positional(cmd),
                                span: e.span,
                            }],
                            span: e.span,
                        }),
                    },
                    e.span,
                );
                self.compile_expr(&call)
            }
            _ => Err(unsup_what(&format!("{:?}", e.kind))),
        }
    }

    /// `zend_compile_simple_var_no_cv` of a global variable named by
    /// `name` (an auto global, or `$GLOBALS[name]`): `ZEND_FETCH_R`
    /// (`ZEND_FETCH_IS` for `isset`/`??`) with `ZEND_FETCH_GLOBAL`, into a
    /// temporary.
    fn compile_global_fetch(&mut self, name: Znode, is: bool, line: u32) -> Znode {
        self.compile_var_fetch(name, ZEND_FETCH_GLOBAL, is, line)
    }

    /// [`Self::compile_global_fetch`] in the table fetch type `ext` names.
    fn compile_var_fetch(&mut self, name: Znode, ext: u32, is: bool, line: u32) -> Znode {
        if !is && ext == ZEND_FETCH_LOCAL {
            if let Znode::Const(ref v) = name {
                if v.as_str()
                    .is_some_and(|s| s.as_bytes() == b"http_response_header")
                {
                    self.push_http_response_header_deprecation(line);
                }
            }
        }
        self.line = line;
        let (at, r) = self.emit_op(
            if is { op::FETCH_IS } else { op::FETCH_R },
            name,
            Znode::Unused,
            true,
        );
        self.ops[at].extended_value = ext;
        r
    }

    /// `zend_alloc_cache_slot`: a run-time cache slot's byte offset.
    fn alloc_cache_slot(&mut self) -> u32 {
        let slot = self.cache_size;
        self.cache_size += 8;
        slot
    }

    /// `zend_alloc_cache_slots(n)` for a site whose entry may stay over
    /// requests ([`crate::kept_cache`]): the first one's offset among the
    /// kept slots, marked with [`KEPT_SLOT`], in an op [`kept_slot_of`]
    /// knows, until [`Self::place_kept_slots`] gives it its place. (The
    /// code of a constant expression runs in the scope it is given, which
    /// may be another each time: its entries are not kept.)
    fn alloc_kept_slots(&mut self, n: u32) -> u32 {
        if self.const_expr {
            let slot = self.cache_size;
            self.cache_size += 8 * n;
            return slot;
        }
        let slot = self.kept_size;
        self.kept_size += 8 * n;
        slot | KEPT_SLOT
    }

    /// Places the kept slots after the others in the run-time cache, when
    /// all ops are there. Returns the number of the first
    /// ([`crate::zend_execute::OpArray::kept_from`]).
    pub(crate) fn place_kept_slots(&mut self) -> u16 {
        let kept = std::mem::take(&mut self.kept_size);
        if kept == 0 {
            return crate::zend_execute::NO_KEPT;
        }
        let first = self.cache_size;
        for o in &mut self.ops {
            if let Some(slot) = kept_slot_of(o) {
                if *slot & KEPT_SLOT != 0 {
                    *slot = (*slot & !KEPT_SLOT) + first;
                }
            }
        }
        self.cache_size += kept;
        // (Behind more slots than the number holds, none is kept.)
        let most = crate::zend_execute::KEPT_VOID - 1;
        u16::try_from(first / 8)
            .ok()
            .filter(|&n| n < most)
            .unwrap_or(crate::zend_execute::NO_KEPT)
    }

    /// `zend_compile_call` of a function declared earlier in the file, by
    /// its plain name (`INIT_FCALL`, a send per argument, `DO_UCALL`); any
    /// other call is not ported yet.
    #[allow(clippy::cast_possible_truncation)]
    fn compile_call(
        &mut self,
        callee: &php_parser::ast::Callee,
        args: &php_parser::ast::ArgList,
    ) -> R<Znode> {
        use php_parser::ast::Callee;
        let fa = std::mem::take(&mut self.call_fa);
        let send = std::mem::take(&mut self.call_send);
        // A first-class callable's callee, or a partial application (C's
        // `is_callable_convert`, its arguments `ZEND_AST_CALLABLE_CONVERT`):
        // the function itself, never `assert()`'s or a special function's
        // compile.
        let fcc = std::mem::take(&mut self.fcc);
        let partial = args.is_partial();
        let cc = fcc || partial;
        // A literal string callee (`'f'()`) is the function's name, fully
        // qualified (`zend_compile_call`: a string `ZEND_AST_ZVAL`, its
        // leading backslash dropped by `zend_resolve_function_name`);
        // `'C::m'()` is `zend_compile_dynamic_call`'s.
        let literal;
        let name = match callee {
            Callee::Name(name) => name,
            Callee::Expr(e) => match &e.kind {
                ExprKind::String(s) if !names_static_method(s) => {
                    literal = php_parser::ast::Name {
                        kind: php_parser::ast::NameKind::FullyQualified,
                        name: s.strip_prefix(b"\\").unwrap_or(s).to_vec(),
                        span: e.span,
                    };
                    &literal
                }
                _ => return self.compile_dynamic_call(e, args),
            },
        };
        // `zend_compile_function_name`: an unqualified name in a namespace
        // is resolved at run time (`zend_compile_ns_call`).
        let (resolved, fully_qualified) = self.ns.resolve_function_name(name);
        if !fully_qualified && self.ns.current.is_some() {
            let short = name.name.to_ascii_lowercase();
            // `zend_compile_assert` of a call resolved at run time
            // (`ZEND_INIT_NS_FCALL_BY_NAME`).
            if short == b"assert" && !cc {
                let lc = ZStr::from(resolved.to_ascii_lowercase().as_slice());
                return self.compile_assert(&resolved, lc, args, Some(short));
            }
            // The global function it may fall back to. (One taking
            // references is sent to as an unknown callee is: each send asks
            // the callee, `ARG_SHOULD_BE_SENT_BY_REF`.)
            // (`assert(...)`, a first-class callable, is the function
            // itself, called as any other; a partial application calls
            // nothing here.)
            if self
                .internal
                .as_ref()
                .and_then(|f| (f.0)(&short))
                .is_some_and(|i| i.refused && !partial && !(fcc && short == b"assert"))
            {
                return Err(unsup());
            }
            let lc = ZStr::from(resolved.to_ascii_lowercase().as_slice());
            // (No frameless branch for a first-class callable or a partial
            // application.)
            return self.compile_ns_call(&resolved, lc, short, args, cc || (fa && !send), fa);
        }
        let lc = ZStr::from(resolved.to_ascii_lowercase().as_slice());
        let num_args = args.args.len() as u32;
        // `ARG_SHOULD_BE_SENT_BY_REF` past the declared parameters: the
        // variadic one's.
        let sends = |mut r: Vec<bool>, variadic: bool| {
            if variadic && r.last() == Some(&true) {
                r.resize(r.len().max(num_args as usize), true);
            }
            r
        };
        // Named or unpacked arguments are sent for the callee's parameters
        // (`fbc`), as a partial application's are.
        let named = args
            .args
            .iter()
            .any(|a| !matches!(a.kind, php_parser::ast::ArgKind::Positional(_)));
        let in_file = self
            .functions
            .iter()
            .find(|(n, _)| n.as_bytes() == lc.as_bytes())
            .map(|(_, f)| {
                let pfa_fbc = (partial || named).then(|| Fbc::of_user(f));
                (
                    f.num_args,
                    f.vars.len() as u32,
                    f.t,
                    sends(f.ref_params.clone(), f.variadic),
                    f.call_notice,
                    pfa_fbc,
                )
            });
        let finalized = match in_file {
            Some(f) => Some(f),
            // Declared in the file but not compiled yet (a recursive or
            // forward call): by name (`zend_compile_ns_call` /
            // `INIT_FCALL_BY_NAME`).
            None if self
                .declared
                .iter()
                .any(|(n, _)| n.as_bytes() == lc.as_bytes()) =>
            {
                return self.compile_call_by_name(&resolved, lc, None, args);
            }
            // Declared before this compile: by code run before an `eval()`,
            // or by another file (not when opcache compiles this one).
            None => self
                .user_fns
                .as_ref()
                .and_then(|l| (l.0)(lc.as_bytes()))
                .map(|u| {
                    let pfa_fbc = (partial || named).then(|| Fbc::of_known_user(&u));
                    let refs = sends(u.ref_params, u.variadic);
                    (u.num_args, u.last_var, u.t, refs, u.call_notice, pfa_fbc)
                }),
        };
        let Some(finalized) = finalized else {
            self.call_fa = fa;
            self.call_send = send;
            self.fcc = fcc;
            return self.compile_internal_call(&resolved, lc, args);
        };
        let (fn_num_args, fn_last_var, fn_t, ref_params, call_notice, fbc) = finalized;
        let line = self.line;
        let (init, _) = self.emit_op(
            op::INIT_FCALL,
            Znode::Unused,
            Znode::Const(Value::Str(lc)),
            false,
        );
        let slot = self.alloc_cache_slot();
        {
            let o = &mut self.ops[init];
            o.result = slot;
            o.lineno = line;
        }
        if partial {
            return self.compile_call_partial(init, args, fbc.as_ref());
        }
        let num_args = self.compile_args_known(args, &ref_params, fbc.as_ref())?;
        // `zend_vm_calc_used_stack(arg_count, fbc)` in bytes, of the
        // positional arguments.
        let used = (crate::vm_stack::CALL_FRAME_SLOT as u32 + num_args + fn_t + fn_last_var
            - fn_num_args.min(num_args))
            * size_of::<Value>() as u32;
        (self.ops[init].op1, self.ops[init].extended_value) = (used, num_args);
        // `zend_compile_call_common`: the call's result a `VAR`
        // (`zend_get_call_op`: `ZEND_DO_FCALL_BY_NAME` for a deprecated or
        // no-discard function, which raises its notice).
        let at = self.get_next_op_at(
            if call_notice {
                op::DO_FCALL_BY_NAME
            } else {
                op::DO_UCALL
            },
            line,
        );
        let r = self.get_temporary_variable();
        let o = &mut self.ops[at];
        // Read (`BP_VAR_R`): the result a temporary (`zend_compile_call_common`).
        (o.result_type, o.result) = (IS_TMP_VAR, r);
        Ok(Znode::Tmp(r))
    }

    /// `zend_compile_const` of an unqualified name in the global namespace:
    /// `true`, `false` and `null`, and the persistent constants
    /// (`zend_try_ct_eval_const`), as literals. A fetch at run time
    /// (`ZEND_FETCH_CONSTANT`) is not ported yet.
    fn compile_const(&mut self, name: &php_parser::ast::Name) -> R<Znode> {
        let (resolved, fully_qualified) = self.ns.resolve_const_name(name);
        // `zend_try_ct_eval_const`: `true`, `false`, `null` (an
        // unqualified name's last part in a namespace), then a constant
        // known at compile time under the resolved name.
        let lookup: &[u8] = if fully_qualified {
            &resolved
        } else {
            resolved.rsplit(|&c| c == b'\\').next().unwrap_or_default()
        };
        if lookup.eq_ignore_ascii_case(b"true") {
            return Ok(Znode::Const(Value::Bool(true)));
        }
        if lookup.eq_ignore_ascii_case(b"false") {
            return Ok(Znode::Const(Value::Bool(false)));
        }
        if lookup.eq_ignore_ascii_case(b"null") {
            return Ok(Znode::Const(Value::Null));
        }
        if let Some(v) = self
            .ct_constants
            .as_ref()
            .and_then(|c| c.get(resolved.as_slice()))
        {
            return Ok(Znode::Const(v));
        }
        // `__COMPILER_HALT_OFFSET__` in a file that ends in
        // `__halt_compiler();`: the offset, a literal (`zend_compile_const`).
        // (In any other file it is an ordinary constant, fetched below.)
        // (`name_ast->attr != ZEND_NAME_RELATIVE`: `namespace\X` in a
        // namespace is the namespace's own constant.)
        if resolved == b"__COMPILER_HALT_OFFSET__"
            || (name.kind != php_parser::ast::NameKind::Relative
                && name.name.as_slice() == b"__COMPILER_HALT_OFFSET__")
        {
            if let Some(off) = self.halt_offset {
                return Ok(Znode::Const(Value::Int(off)));
            }
        }
        // `zend_emit_fetch_constant` (`zend_add_const_name_literal`: the
        // name; with a namespace part, the name with that part in lower
        // case; for an unqualified name in a namespace, or a name with no
        // namespace part, the unqualified name), a cache slot.
        let unqualified = !fully_qualified && self.ns.current.is_some();
        let (at, r) = self.emit_op(
            op::FETCH_CONSTANT,
            Znode::Unused,
            Znode::Const(Value::Str(ZStr::from(&resolved[..]))),
            true,
        );
        match resolved.iter().rposition(|&c| c == b'\\') {
            Some(p) => {
                let mut k = resolved[..p].to_ascii_lowercase();
                k.extend_from_slice(&resolved[p..]);
                self.add_literal(Value::Str(ZStr::from(k)));
                if unqualified {
                    self.add_literal(Value::Str(ZStr::from(&resolved[p + 1..])));
                }
            }
            None => {
                self.add_literal(Value::Str(ZStr::from(&resolved[..])));
            }
        }
        let slot = self.alloc_cache_slot();
        // (A second word: the cache holds the constant's value, which our
        // table may move, rather than C's pointer to it.)
        self.alloc_cache_slot();
        self.ops[at].op1 = if unqualified {
            IS_CONSTANT_UNQUALIFIED_IN_NAMESPACE
        } else {
            0
        };
        self.ops[at].extended_value = slot;
        Ok(r)
    }

    /// `zend_compile_func_cuf`: `call_user_func($f, ...)` as the call
    /// itself: `zend_compile_init_user_func` (a literal name of a function
    /// the compiler knows, `zend_try_compile_ct_bound_init_user_func`:
    /// `ZEND_INIT_FCALL`; anything else `ZEND_INIT_USER_CALL`, its `op1`
    /// the name `call_user_func`), a `ZEND_SEND_USER` per argument, and
    /// `ZEND_DO_FCALL`.
    #[allow(clippy::cast_possible_truncation)]
    fn compile_func_cuf(&mut self, args: &php_parser::ast::ArgList) -> R<Znode> {
        use php_parser::ast::ArgKind;
        let exprs: Vec<&Expr> = args
            .args
            .iter()
            .map(|a| match &a.kind {
                ArgKind::Positional(e) => Ok(e),
                _ => Err(unsup()),
            })
            .collect::<R<_>>()?;
        let num_args = exprs.len() as u32 - 1;
        // (No op here resets `CG(zend_lineno)`: each keeps the line the
        // expression compiled before it left, the `ZEND_DO_FCALL` the last
        // argument's.)
        if !self.try_compile_ct_bound_init_user_func(exprs[0], num_args)? {
            let name = self.compile_expr(exprs[0])?;
            let (at, _) = self.emit_op(
                op::INIT_USER_CALL,
                Znode::Const(Value::Str(ZStr::from(&b"call_user_func"[..]))),
                name,
                false,
            );
            self.ops[at].extended_value = num_args;
        }
        for (i, e) in exprs.iter().enumerate().skip(1) {
            let n = self.compile_expr(e)?;
            let (at, _) = self.emit_op(op::SEND_USER, n, Znode::Unused, false);
            let o = &mut self.ops[at];
            (o.op2_type, o.op2) = (IS_UNUSED, i as u32);
            o.result = ex_num_to_var(i as u32 - 1);
        }
        let at = self.get_next_op(op::DO_FCALL);
        let r = self.get_temporary_variable();
        (self.ops[at].result_type, self.ops[at].result) = (IS_TMP_VAR, r);
        Ok(Znode::Tmp(r))
    }

    /// `zend_compile_func_cufa`: `call_user_func_array($f, $args)` as the
    /// call itself: `zend_compile_init_user_func` with no positional
    /// arguments, `ZEND_SEND_ARRAY` of the array (string keys named),
    /// `ZEND_CHECK_UNDEF_ARGS`, `ZEND_DO_FCALL` marked
    /// `ZEND_FCALL_MAY_HAVE_EXTRA_NAMED_PARAMS`. (The `array_slice(...)`
    /// form, `ZEND_SEND_ARRAY` with the slice's length: not ported yet.)
    fn compile_func_cufa(&mut self, args: &php_parser::ast::ArgList) -> R<Znode> {
        use php_parser::ast::ArgKind;
        let (ArgKind::Positional(f), ArgKind::Positional(a)) =
            (&args.args[0].kind, &args.args[1].kind)
        else {
            return Err(unsup());
        };
        // (As `zend_compile_func_cuf`: no op resets the line.)
        if !self.try_compile_ct_bound_init_user_func(f, 0)? {
            let name = self.compile_expr(f)?;
            let (at, _) = self.emit_op(
                op::INIT_USER_CALL,
                Znode::Const(Value::Str(ZStr::from(&b"call_user_func_array"[..]))),
                name,
                false,
            );
            self.ops[at].extended_value = 0;
        }
        // `array_slice($array, offset, $length)` (the name resolved as a
        // call's is, three positional arguments, the offset an integer
        // literal from 0 to 2^31-1): its array and length, then
        // `ZEND_SEND_ARRAY` of them with the offset in `extended_value`,
        // the slice sent with no `array_slice()` call (no named arguments:
        // its keys are not kept), `ZEND_DO_FCALL`.
        if let ExprKind::Call {
            callee,
            args: inner,
        } = &a.kind
        {
            if let php_parser::ast::Callee::Name(n) = &**callee {
                let (resolved, _) = self.ns.resolve_function_name(n);
                if let ([x, y, z], true) = (
                    inner.args.as_slice(),
                    resolved.eq_ignore_ascii_case(b"array_slice"),
                ) {
                    if let (
                        ArgKind::Positional(arr),
                        ArgKind::Positional(Expr {
                            kind: ExprKind::Int(offset),
                            ..
                        }),
                        ArgKind::Positional(len),
                    ) = (&x.kind, &y.kind, &z.kind)
                    {
                        if (0..=0x7fff_ffff).contains(offset) {
                            let arr = self.compile_expr(arr)?;
                            let len = self.compile_expr(len)?;
                            let (at, _) = self.emit_op(op::SEND_ARRAY, arr, len, false);
                            self.ops[at].extended_value = *offset as u32;
                            let at = self.get_next_op(op::DO_FCALL);
                            let r = self.get_temporary_variable();
                            (self.ops[at].result_type, self.ops[at].result) = (IS_TMP_VAR, r);
                            return Ok(Znode::Tmp(r));
                        }
                    }
                }
            }
        }
        let n = self.compile_expr(a)?;
        self.emit_op(op::SEND_ARRAY, n, Znode::Unused, false);
        self.emit_op(op::CHECK_UNDEF_ARGS, Znode::Unused, Znode::Unused, false);
        self.extra_named_args = true;
        let at = self.get_next_op(op::DO_FCALL);
        let r = self.get_temporary_variable();
        (self.ops[at].result_type, self.ops[at].result) = (IS_TMP_VAR, r);
        Ok(Znode::Tmp(r))
    }

    /// `zend_try_compile_ct_bound_init_user_func`: a literal string naming
    /// a function in `CG(function_table)` (one compiled before in the file,
    /// or an internal one the file does not declare): its `ZEND_INIT_FCALL`.
    /// (Internal functions reading their caller's frame are left to the
    /// old ops.)
    #[allow(clippy::cast_possible_truncation)]
    fn try_compile_ct_bound_init_user_func(&mut self, name: &Expr, num_args: u32) -> R<bool> {
        let ExprKind::String(s) = &name.kind else {
            return Ok(false);
        };
        let lc = s.to_ascii_lowercase();
        let in_file = self
            .functions
            .iter()
            .find(|(n, _)| n.as_bytes() == lc.as_slice())
            .map(|(_, f)| (f.num_args, f.vars.len() as u32, f.t));
        let declared = || {
            self.declared
                .iter()
                .any(|(n, _)| n.as_bytes() == lc.as_slice())
        };
        // One declared before this compile ([`KnownUser`]).
        let callee = in_file.or_else(|| {
            (!declared())
                .then(|| self.user_fns.as_ref().and_then(|l| (l.0)(&lc)))
                .flatten()
                .map(|u| (u.num_args, u.last_var, u.t))
        });
        let internal = callee.is_none();
        let used = if let Some((fn_num_args, fn_last_var, fn_t)) = callee {
            crate::vm_stack::CALL_FRAME_SLOT as u32 + num_args + fn_t + fn_last_var
                - fn_num_args.min(num_args)
        } else {
            if declared() {
                return Ok(false);
            }
            match self.internal.as_ref().and_then(|f| (f.0)(&lc)) {
                // (`assert()` called by name here is a plain call of the
                // function: a partial application's closure calls it so.)
                Some(info) if !info.refused || lc.as_slice() == b"assert" => {}
                Some(_) => return Err(unsup_what(&php_runtime::message::text(&lc))),
                None => return Ok(false),
            }
            crate::vm_stack::CALL_FRAME_SLOT as u32 + num_args
        };
        let line = self.line;
        let (init, _) = self.emit_op(
            op::INIT_FCALL,
            Znode::Unused,
            Znode::Const(Value::Str(ZStr::from(lc))),
            false,
        );
        // (An internal function is the same one in every request.)
        let slot = if internal {
            self.alloc_kept_slots(1)
        } else {
            self.alloc_cache_slot()
        };
        let o = &mut self.ops[init];
        o.op1 = used * size_of::<Value>() as u32;
        o.extended_value = num_args;
        o.result = slot;
        o.lineno = line;
        Ok(true)
    }

    /// `zend_compile_assert`: with `zend.assertions` at or above 0,
    /// `ZEND_ASSERT_CHECK` (jumping past the call, its result `true`, when
    /// assertions are off at run time), then the call of `assert()` with,
    /// for a single argument, the message `assert(<the argument>)` added
    /// (`zend_ast_export`; as `description:` after a named one); below 0,
    /// `true` without compiling the arguments.
    #[allow(clippy::cast_possible_truncation)]
    fn compile_assert(
        &mut self,
        name: &[u8],
        lc: ZStr,
        args: &php_parser::ast::ArgList,
        ns_short: Option<Vec<u8>>,
    ) -> R<Znode> {
        use php_parser::ast::{Arg, ArgKind, Ident};
        let Some(assertions) = self.assertions else {
            return Err(unsup_what("assert"));
        };
        if assertions < 0 {
            return Ok(Znode::Const(Value::Bool(true)));
        }
        let line = self.line;
        let check = self.ops.len();
        self.emit_op(op::ASSERT_CHECK, Znode::Unused, Znode::Unused, false);
        let mut with_msg;
        let args = if let [a] = args.args.as_slice() {
            let msg = Expr {
                kind: ExprKind::String(php_parser::export::assert_message(a)),
                span: a.span,
            };
            let kind = match &a.kind {
                ArgKind::Positional(_) => ArgKind::Positional(msg),
                ArgKind::Named { .. } => ArgKind::Named {
                    name: Box::new(Ident {
                        name: Box::from(&b"description"[..]),
                        span: a.span,
                    }),
                    value: msg,
                },
                ArgKind::Unpack(_) => {
                    return Err(CompileFail::Error(crate::compiler::CompileError::new(
                        "Cannot use positional argument after argument unpacking",
                        a.span.line,
                        Vec::new(),
                    )));
                }
                _ => return Err(unsup()),
            };
            with_msg = args.clone();
            with_msg.args.push(Arg { kind, span: a.span });
            &with_msg
        } else {
            args
        };
        let r = if let Some(short) = ns_short {
            self.compile_call_by_name(name, lc, Some(short), args)
        } else {
            self.in_assert = true;
            let r = self.compile_internal_call(name, lc, args);
            self.in_assert = false;
            r
        };
        let r = r?;
        self.line = line;
        let next = self.ops.len() as u32;
        let o = &mut self.ops[check];
        o.op2 = next;
        if let Znode::Tmp(t) = r {
            (o.result_type, o.result) = (IS_TMP_VAR, t);
        } else {
            return Err(unsup());
        }
        Ok(r)
    }

    /// `zend_compile_call` of an internal function bound at compile time:
    /// `INIT_FCALL` (its frame the header and the arguments), a send per
    /// argument, `DO_ICALL`. The functions C compiles to their own ops
    /// (`zend_try_compile_special_func`) or to `ZEND_FRAMELESS_ICALL_*`, and
    /// those taking a reference or deprecated, are not ported yet.
    #[allow(clippy::cast_possible_truncation)]
    fn compile_internal_call(
        &mut self,
        name: &[u8],
        lc: ZStr,
        args: &php_parser::ast::ArgList,
    ) -> R<Znode> {
        use php_parser::ast::ArgKind;
        let fa = std::mem::take(&mut self.call_fa);
        let send = std::mem::take(&mut self.call_send);
        // A first-class callable's callee, or a partial application: the
        // function itself, never its special compile
        // (`!is_callable_convert`).
        let fcc = std::mem::take(&mut self.fcc);
        let partial = args.is_partial();
        let cc = fcc || partial;
        let Some(info) = self.internal.as_ref().and_then(|f| (f.0)(lc.as_bytes())) else {
            // Not known at compile time (declared at run time, by an
            // included file or `declare` of another unit): by name
            // (`ZEND_INIT_FCALL_BY_NAME`).
            return self.compile_call_by_name(name, lc, None, args);
        };
        // `zend_compile_func_num_args` / `zend_compile_func_get_args`: in a
        // function, without arguments, their own ops.
        if args.args.is_empty() && !self.function_name.is_empty() && !cc {
            let opcode = match lc.as_bytes() {
                b"func_num_args" => Some(op::FUNC_NUM_ARGS),
                b"func_get_args" => Some(op::FUNC_GET_ARGS),
                _ => None,
            };
            if let Some(opcode) = opcode {
                return Ok(self.emit_op(opcode, Znode::Unused, Znode::Unused, true).1);
            }
        }
        if lc.as_bytes() == b"assert" && !std::mem::take(&mut self.in_assert) && !cc {
            return self.compile_assert(name, lc, args, None);
        }
        // (A partial application calls nothing here: the closure it makes
        // calls the function, `ZEND_ACC2_FORBID_DYN_CALLS` checked then.)
        if info.refused && lc.as_bytes() != b"assert" && !partial {
            return Err(unsup_what(&php_runtime::message::text(lc.as_bytes())));
        }
        // A partial application: `ZEND_INIT_FCALL`, its frame sized when the
        // arguments are known (`zend_compile_call_partial`).
        if partial {
            let pfa_fbc = Fbc::of_internal(&info);
            let line = self.line;
            let (init, _) = self.emit_op(
                op::INIT_FCALL,
                Znode::Unused,
                Znode::Const(Value::Str(lc)),
                false,
            );
            let slot = self.alloc_kept_slots(1);
            let o = &mut self.ops[init];
            o.result = slot;
            o.lineno = line;
            return self.compile_call_partial(init, args, Some(&pfa_fbc));
        }
        let num_args = args.args.len() as u32;
        // Named arguments passed in the parameters' order are positional
        // (`zend_compile_args`: `arg_num == arg_count + 1`); others are not
        // ported yet. A call with any is neither special nor frameless
        // (`zend_args_contain_unpack_or_named`).
        let named = args
            .args
            .iter()
            .any(|a| matches!(a.kind, php_parser::ast::ArgKind::Named { .. }));
        let unpack = args
            .args
            .iter()
            .any(|a| matches!(a.kind, php_parser::ast::ArgKind::Unpack(_)));
        let declared = info.names.len().saturating_sub(usize::from(info.variadic));
        let in_order = if named && !unpack {
            in_order_named(args, &info.names[..declared])
        } else {
            None
        };
        if unpack || (named && in_order.is_none()) {
            // Arguments unpacked, or named out of order: `ZEND_INIT_FCALL`
            // of the positional ones, the sends as for a callee resolved at
            // run time (`ZEND_SEND_UNPACK`, the names, `ZEND_CHECK_UNDEF_ARGS`),
            // `ZEND_DO_ICALL` (`ZEND_DO_FCALL_BY_NAME` for a deprecated one).
            let line = self.line;
            let (init, _) = self.emit_op(
                op::INIT_FCALL,
                Znode::Unused,
                Znode::Const(Value::Str(lc)),
                false,
            );
            let slot = self.alloc_kept_slots(1);
            let argc = self.compile_args_unknown(args)?;
            let o = &mut self.ops[init];
            o.op1 = (crate::vm_stack::CALL_FRAME_SLOT as u32 + argc) * size_of::<Value>() as u32;
            o.extended_value = argc;
            o.result = slot;
            o.lineno = line;
            let at = self.get_next_op_at(
                if info.deprecated {
                    op::DO_FCALL_BY_NAME
                } else {
                    op::DO_ICALL
                },
                line,
            );
            let r = self.get_temporary_variable();
            (self.ops[at].result_type, self.ops[at].result) = (IS_TMP_VAR, r);
            return Ok(Znode::Tmp(r));
        }
        let args = match &in_order {
            Some(a) => a,
            None => args,
        };
        if args
            .args
            .iter()
            .any(|a| !matches!(a.kind, php_parser::ast::ArgKind::Positional(_)))
        {
            return Err(unsup());
        }
        // `zend_try_compile_special_func_ex` (`chr()` and `ord()` only
        // for `BP_VAR_R`).
        if !named && !cc && !self.no_builtins && (!fa || !matches!(lc.as_bytes(), b"chr" | b"ord"))
        {
            if let Some(r) = self.try_compile_special_func(lc.as_bytes(), args) {
                return r;
            }
        }
        // `find_frameless_function_info`: the first arity that takes the
        // arguments, for a call that is read or sent to a callee unknown at
        // compile time (its result then sent as a value); not for one
        // compiled for writing (`$x = &min(...)`).
        if let Some(offset) = (!named && !cc && (!fa || send))
            .then_some(())
            .and_then(|()| frameless_offset(lc.as_bytes(), &info, num_args))
        {
            return self.compile_frameless_icall(
                args,
                offset,
                crate::zend_execute::FLF_FUNCTIONS[offset as usize].1,
                None,
            );
        }
        let line = self.line;
        let (init, _) = self.emit_op(
            op::INIT_FCALL,
            Znode::Unused,
            Znode::Const(Value::Str(lc)),
            false,
        );
        let slot = self.alloc_kept_slots(1);
        {
            let o = &mut self.ops[init];
            // `zend_vm_calc_used_stack` of an internal function.
            o.op1 =
                (crate::vm_stack::CALL_FRAME_SLOT as u32 + num_args) * size_of::<Value>() as u32;
            o.extended_value = num_args;
            o.result = slot;
            o.lineno = line;
        }
        for (i, a) in args.args.iter().enumerate() {
            let ArgKind::Positional(e) = &a.kind else {
                return Err(unsup());
            };
            // `ARG_SHOULD_BE_SENT_BY_REF`: a plain variable `ZEND_SEND_REF`;
            // a value to a `PREFER_REF` parameter by value; anything else to
            // a parameter taken by reference (an element, a property, a
            // call's result, a value) not ported yet.
            let mode = info
                .ref_modes
                .get(i)
                .or_else(|| info.ref_modes.last().filter(|_| info.variadic))
                .copied();
            if let Some((true, prefer)) = mode {
                if let Some(n) = self.compile_send_ref_var(e)? {
                    let (at, _) = self.emit_op(op::SEND_REF, n, Znode::Unused, false);
                    let o = &mut self.ops[at];
                    o.op2 = i as u32 + 1;
                    o.result = ex_num_to_var(i as u32);
                    continue;
                }
                if let Some((opcode, n)) = self.compile_call_arg_to_ref(e, !prefer)? {
                    let (at, _) = self.emit_op(opcode, n, Znode::Unused, false);
                    let o = &mut self.ops[at];
                    o.op2 = i as u32 + 1;
                    o.result = ex_num_to_var(i as u32);
                    continue;
                }
                if !prefer || !is_not_variable(e) {
                    let (opcode, n) = self.compile_other_arg_to_ref(e, !prefer)?;
                    let (at, _) = self.emit_op(opcode, n, Znode::Unused, false);
                    let o = &mut self.ops[at];
                    o.op2 = i as u32 + 1;
                    o.result = ex_num_to_var(i as u32);
                    continue;
                }
            }
            let n = self.compile_expr(e)?;
            // `zend_compile_args` with the callee known and the argument
            // by value: a variable or a call's result `SEND_VAR`, a
            // temporary (`new`'s object too) `SEND_VAL`.
            let opcode = if matches!(n, Znode::Cv(_) | Znode::Var(_)) {
                op::SEND_VAR
            } else {
                op::SEND_VAL
            };
            let (at, _) = self.emit_op(opcode, n, Znode::Unused, false);
            let o = &mut self.ops[at];
            o.op2 = i as u32 + 1;
            o.result = ex_num_to_var(i as u32);
        }
        let at = self.get_next_op_at(
            if info.deprecated {
                op::DO_FCALL_BY_NAME
            } else {
                op::DO_ICALL
            },
            line,
        );
        let r = self.get_temporary_variable();
        let o = &mut self.ops[at];
        // Read (`BP_VAR_R`): the result a temporary (`zend_compile_call_common`).
        (o.result_type, o.result) = (IS_TMP_VAR, r);
        Ok(Znode::Tmp(r))
    }

    /// `zend_compile_isset_or_empty` of a compiled variable
    /// (`ZEND_ISSET_ISEMPTY_CV`); `empty()` of an expression is `!expr`.
    fn compile_isset_or_empty(&mut self, var: &Expr, empty: bool, line: u32) -> R<Znode> {
        let is_globals =
            |e: &Expr| matches!(&e.kind, ExprKind::Var(VarName::Name(n)) if &*n.name == b"GLOBALS");
        // `is_globals_fetch`: `isset($GLOBALS)` is true, `empty()` false.
        if is_globals(var) {
            return Ok(Znode::Const(Value::Bool(!empty)));
        }
        // `is_global_var_fetch`: the global variable named, by
        // `ZEND_ISSET_ISEMPTY_VAR` with `ZEND_FETCH_GLOBAL` (a literal name
        // converted to a string here, `convert_to_string`).
        if let ExprKind::Dim { base, index } = &var.kind {
            if is_globals(base) {
                let Some(index) = index else {
                    return Err(unsup());
                };
                let name = match self.compile_expr(index)? {
                    Znode::Const(v) => {
                        Znode::Const(Value::Str(self.ct_to_zstr(&v).ok_or_else(|| unsup())?))
                    }
                    n => n,
                };
                self.line = line;
                let (at, r) = self.emit_op(op::ISSET_ISEMPTY_VAR, name, Znode::Unused, true);
                self.ops[at].extended_value =
                    ZEND_FETCH_GLOBAL | if empty { ZEND_ISEMPTY } else { 0 };
                return Ok(r);
            }
        }
        if let ExprKind::Dim { .. } | ExprKind::Prop { .. } = &var.kind {
            return self
                .compile_fetch_chain(var, true, Some(empty))
                .map(|(r, _)| r);
        }
        if let ExprKind::StaticProp { class, name, .. } = &var.kind {
            // `zend_compile_static_prop` for `BP_VAR_IS`, made
            // `ZEND_ISSET_ISEMPTY_STATIC_PROP`.
            let at = self.compile_static_prop(class, name, op::ISSET_ISEMPTY_STATIC_PROP)?;
            let r = self.get_temporary_variable();
            (self.ops[at].result_type, self.ops[at].result) = (IS_TMP_VAR, r);
            if empty {
                self.ops[at].extended_value |= ZEND_ISEMPTY;
            }
            return Ok(Znode::Tmp(r));
        }
        // `$$name`: `ZEND_FETCH_IS` made `ZEND_ISSET_ISEMPTY_VAR`.
        if let ExprKind::Var(VarName::Expr(name)) = &var.kind {
            let (n, ext) = self.compile_var_name(name)?;
            self.line = line;
            let (at, r) = self.emit_op(op::ISSET_ISEMPTY_VAR, n, Znode::Unused, true);
            self.ops[at].extended_value = ext | if empty { ZEND_ISEMPTY } else { 0 };
            return Ok(r);
        }
        let ExprKind::Var(VarName::Name(n)) = &var.kind else {
            if empty && !matches!(var.kind, ExprKind::Var(_)) && is_not_variable(var) {
                let n = self.compile_expr(var)?;
                if let Znode::Const(v) = &n {
                    if let Some(t) = const_is_true(v) {
                        return Ok(Znode::Const(Value::Bool(!t)));
                    }
                }
                self.line = line;
                return Ok(self.emit_op(op::BOOL_NOT, n, Znode::Unused, true).1);
            }
            return Err(unsup());
        };
        // An auto global (`zend_compile_simple_var_no_cv` made
        // `ZEND_ISSET_ISEMPTY_VAR` with `ZEND_FETCH_GLOBAL`).
        if is_auto_global(&n.name) {
            self.line = line;
            let name = Znode::Const(Value::Str(ZStr::from(&n.name[..])));
            let (at, r) = self.emit_op(op::ISSET_ISEMPTY_VAR, name, Znode::Unused, true);
            self.ops[at].extended_value = ZEND_FETCH_GLOBAL | if empty { ZEND_ISEMPTY } else { 0 };
            return Ok(r);
        }
        // `isset($this)` (`is_this_fetch`): `ZEND_ISSET_ISEMPTY_THIS`.
        if &*n.name == b"this" {
            self.line = line;
            let (at, r) = self.emit_op(op::ISSET_ISEMPTY_THIS, Znode::Unused, Znode::Unused, true);
            if empty {
                self.ops[at].extended_value |= ZEND_ISEMPTY;
            }
            return Ok(r);
        }
        if !is_simple_cv(&n.name) {
            return Err(unsup());
        }
        let cv = Znode::Cv(self.lookup_cv(&n.name));
        self.line = line;
        let (at, r) = self.emit_op(op::ISSET_ISEMPTY_CV, cv, Znode::Unused, true);
        if empty {
            self.ops[at].extended_value |= ZEND_ISEMPTY;
        }
        Ok(r)
    }

    /// `zend_compile_array`: a constant array as a literal
    /// (`zend_try_ct_eval_array`), else `ZEND_INIT_ARRAY` with the first
    /// element (the size hint, and `ZEND_ARRAY_NOT_PACKED` for a literal
    /// string key) and a `ZEND_ADD_ARRAY_ELEMENT` per other one. (By
    /// reference and unpacked elements are not ported yet.)
    #[allow(clippy::cast_possible_truncation)]
    fn compile_array(
        &mut self,
        items: &[Option<php_parser::ast::ArrayItem>],
        line: u32,
    ) -> R<Znode> {
        if let Some(v) = self.try_ct_eval_array(items) {
            return Ok(Znode::Const(v));
        }
        if let Some(key_line) = self.const_array_illegal_key(items) {
            return Err(cerr("Illegal offset type", key_line));
        }
        // `zend_try_ct_eval_array`: if every item is constant and an unpacked
        // item is not an array, PHP reports a compile-time fatal error rather
        // than a runtime `Error` — fall back to the old compiler for the error.
        if items.iter().any(|it| it.as_ref().is_some_and(|i| i.unpack)) {
            let mut all_const = true;
            let mut bad_unpack: Option<(String, u32)> = None;
            for item in items {
                let Some(it) = item else {
                    all_const = false;
                    break;
                };
                if it.unpack {
                    match self.eval_const_expr(&it.value) {
                        Some(v) => {
                            if !v.ty_in(php_runtime::tymask::ARRAY) && bad_unpack.is_none() {
                                bad_unpack = Some((v.value_name(), it.value.span.line));
                            }
                        }
                        None => {
                            all_const = false;
                            break;
                        }
                    }
                } else if it.by_ref
                    || self.eval_const_expr(&it.value).is_none()
                    || it
                        .key
                        .as_ref()
                        .is_some_and(|k| self.eval_const_expr(k).is_none())
                {
                    all_const = false;
                    break;
                }
            }
            if all_const {
                if let Some((ty_name, uline)) = bad_unpack {
                    return Err(cerr(
                        format!("Only arrays and Traversables can be unpacked, {ty_name} given"),
                        uline,
                    ));
                }
            }
        }
        let mut packed = true;
        let mut result = 0u32;
        let mut init = 0usize;
        for (i, item) in items.iter().enumerate() {
            let Some(item) = item else {
                return Err(cerr("Cannot use empty array elements in arrays", line));
            };
            if item.unpack {
                // `ZEND_AST_UNPACK`: the value, an empty `ZEND_INIT_ARRAY`
                // first if it is the first element, `ZEND_ADD_ARRAY_UNPACK`.
                let value = self.compile_expr(&item.value)?;
                if i == 0 {
                    let (at, r) = self.emit_op(op::INIT_ARRAY, Znode::Unused, Znode::Unused, true);
                    let Znode::Tmp(t) = r else {
                        unreachable!("a temporary")
                    };
                    (init, result) = (at, t);
                }
                let (at, _) = self.emit_op(op::ADD_ARRAY_UNPACK, value, Znode::Unused, false);
                (self.ops[at].result_type, self.ops[at].result) = (IS_TMP_VAR, result);
                continue;
            }
            let key = match &item.key {
                Some(k) => {
                    // `zend_handle_numeric_op`.
                    let n = match self.compile_expr(k)? {
                        Znode::Const(v) => Znode::Const(
                            match v.as_str().and_then(|s| {
                                php_runtime::numeric::handle_numeric_str(s.as_bytes())
                            }) {
                                Some(i) => Value::Int(i),
                                None => v,
                            },
                        ),
                        n => n,
                    };
                    if let Znode::Const(v) = &n {
                        if v.as_str().is_some() {
                            packed = false;
                        }
                    }
                    n
                }
                None => Znode::Unused,
            };
            let value = if item.by_ref {
                // `zend_compile_var(BP_VAR_W, by_ref = 1)`
                // (`zend_compile_var_inner` starts on the variable's line).
                self.line = item.value.span.line;
                match &item.value.kind {
                    ExprKind::Var(VarName::Name(n)) if is_simple_cv(&n.name) => {
                        Znode::Cv(self.lookup_cv_w(&n.name))
                    }
                    // `$this` (`zend_compile_simple_var` for `BP_VAR_W`:
                    // `ZEND_FETCH_THIS` into a `VAR`).
                    ExprKind::Var(VarName::Name(n)) if &*n.name == b"this" => {
                        self.line = item.value.span.line;
                        let (at, _) =
                            self.emit_op(op::FETCH_THIS, Znode::Unused, Znode::Unused, false);
                        let r = self.get_temporary_variable();
                        (self.ops[at].result_type, self.ops[at].result) =
                            (crate::zend_op::IS_VAR, r);
                        Znode::Var(r)
                    }
                    ExprKind::Var(v) if var_by_name(v) => {
                        let mut delayed = Vec::new();
                        let var = self.delayed_compile_var_w(&item.value, &mut delayed, FETCH_W)?;
                        self.emit_delayed_w(delayed);
                        var
                    }
                    ExprKind::Dim { .. }
                    | ExprKind::Prop {
                        nullsafe: false, ..
                    } => {
                        let mut delayed = Vec::new();
                        let var = self.delayed_compile_var_w(&item.value, &mut delayed, FETCH_W)?;
                        mark_fetch_by_ref(&mut delayed);
                        self.emit_delayed_w(delayed);
                        var
                    }
                    _ => return Err(unsup()),
                }
            } else {
                self.compile_expr(&item.value)?
            };
            // (`zend_compile_array` never resets the line: each element's op
            // is on the line its value's compile left.)
            if i == 0 {
                let (at, r) = self.emit_op(op::INIT_ARRAY, value, key, true);
                self.ops[at].extended_value = (items.len() as u32) << ZEND_ARRAY_SIZE_SHIFT;
                let Znode::Tmp(t) = r else {
                    unreachable!("a temporary")
                };
                (init, result) = (at, t);
            } else {
                let (at, _) = self.emit_op(op::ADD_ARRAY_ELEMENT, value, key, false);
                (self.ops[at].result_type, self.ops[at].result) = (IS_TMP_VAR, result);
            }
            // `opline->extended_value |= by_ref`.
            let last = self.ops.len() - 1;
            self.ops[last].extended_value |= u32::from(item.by_ref);
        }
        if !packed {
            self.ops[init].extended_value |= ZEND_ARRAY_NOT_PACKED;
        }
        Ok(Znode::Tmp(result))
    }

    /// `zend_try_ct_eval_array`'s "Illegal offset type": every item is
    /// constant and, building in order, a key is an array before a `null`
    /// or inexact float key leaves the array to run time. The key's line.
    fn const_array_illegal_key(&self, items: &[Option<php_parser::ast::ArrayItem>]) -> Option<u32> {
        use php_runtime::Kind;
        let all_const = items.iter().all(|it| {
            it.as_ref().is_some_and(|i| {
                !i.by_ref
                    && !i.unpack
                    && self.eval_const_expr(&i.value).is_some()
                    && i.key
                        .as_ref()
                        .is_none_or(|k| self.eval_const_expr(k).is_some())
            })
        });
        if !all_const {
            return None;
        }
        for k in items.iter().flatten().filter_map(|i| i.key.as_ref()) {
            match self.eval_const_expr(k)?.kind() {
                Kind::Int(_) | Kind::Str(_) | Kind::Bool(_) => {}
                Kind::Float(f) =>
                {
                    #[allow(clippy::cast_precision_loss, clippy::float_cmp)]
                    if php_runtime::convert::dval_to_lval_silent(*f) as f64 != *f {
                        return None;
                    }
                }
                Kind::Array(_) => return Some(k.span.line),
                _ => return None,
            }
        }
        None
    }

    /// `zend_try_ct_eval_array`: an array whose elements and keys are all
    /// constant (`zend_eval_const_expr`), built at compile time.
    fn try_ct_eval_array(&self, items: &[Option<php_parser::ast::ArrayItem>]) -> Option<Value> {
        use php_runtime::{ArrayKey, HashTable, Kind, ZArray};
        // `[]` is the shared empty array (`ZVAL_EMPTY_ARRAY`).
        if items.is_empty() {
            return Some(Value::Array(ZArray::new()));
        }
        let mut elems = Vec::with_capacity(items.len());
        for item in items {
            let item = item.as_ref()?;
            if item.by_ref || item.unpack {
                return None;
            }
            let key = match &item.key {
                Some(k) => Some(self.eval_const_expr(k)?),
                None => None,
            };
            elems.push((key, self.eval_const_expr(&item.value)?));
        }
        let mut t = HashTable::with_capacity(elems.len());
        for (k, v) in elems {
            let Some(k) = k else {
                t.push(v).ok()?;
                continue;
            };
            let key = match k.kind() {
                Kind::Int(i) => ArrayKey::Int(*i),
                Kind::Str(s) => ArrayKey::from_zstr(s),
                Kind::Float(f) => {
                    let l = php_runtime::convert::dval_to_lval_silent(*f);
                    #[allow(clippy::cast_precision_loss, clippy::float_cmp)]
                    if l as f64 != *f {
                        // An incompatible float warns: left to run time.
                        return None;
                    }
                    ArrayKey::Int(l)
                }
                Kind::Bool(b) => ArrayKey::Int(i64::from(*b)),
                _ => return None,
            };
            t.insert(key, v);
        }
        Some(Value::Array(ZArray::from_table(t)))
    }

    /// `zend_eval_const_expr` of what this port folds: literals, magic
    /// constants, constants substituted at compile time, unary `-`/`+` of a
    /// number, binary ops `zend_try_ct_eval_binary_op` folds, and constant
    /// arrays.
    fn eval_const_expr(&self, e: &Expr) -> Option<Value> {
        use php_parser::ast::UnaryOp;
        match &e.kind {
            ExprKind::Int(i) => Some(Value::Int(*i)),
            ExprKind::Float(f) => Some(Value::Float(*f)),
            ExprKind::String(s) => Some(Value::Str(ZStr::from(&s[..]))),
            // `zend_try_compile_const_expr_resolve_class_name`: a named
            // class's name, `self::class` in a class's method.
            ExprKind::ClassName(class) => match &**class {
                php_parser::ast::ClassRef::Name(n)
                    if n.kind != php_parser::ast::NameKind::Qualified
                        && n.name.eq_ignore_ascii_case(b"self") =>
                {
                    self.class_name
                        .clone()
                        .filter(|_| self.scope_known())
                        .map(Value::Str)
                }
                php_parser::ast::ClassRef::Name(n) => self
                    .plain_class_name(n)
                    .ok()
                    .map(|c| Value::Str(ZStr::from(c))),
                php_parser::ast::ClassRef::Expr(_) => None,
            },
            ExprKind::Const(n) if n.kind == php_parser::ast::NameKind::Unqualified => {
                let w: &[u8] = &n.name;
                if w.eq_ignore_ascii_case(b"true") {
                    return Some(Value::Bool(true));
                }
                if w.eq_ignore_ascii_case(b"false") {
                    return Some(Value::Bool(false));
                }
                if w.eq_ignore_ascii_case(b"null") {
                    return Some(Value::Null);
                }
                // In a namespace the name is the namespace's first (a
                // run-time fallback): not evaluated here.
                if self.ns.current.is_some() {
                    return None;
                }
                self.ct_constants.as_ref().and_then(|c| c.get(w))
            }
            ExprKind::Unary {
                op: uop @ (UnaryOp::Minus | UnaryOp::Plus),
                expr,
            } => {
                let v = self.eval_const_expr(expr)?;
                let sign = if *uop == UnaryOp::Minus { -1 } else { 1 };
                ct_eval_quiet(op::MUL, &v, &Value::Int(sign), self.precision)
            }
            ExprKind::Binary {
                op: bop,
                left,
                right,
            } => {
                let (opcode, swap) = binary_opcode(*bop)?;
                let (a, b) = (self.eval_const_expr(left)?, self.eval_const_expr(right)?);
                let (a, b) = if swap { (b, a) } else { (a, b) };
                ct_eval_quiet(opcode, &a, &b, self.precision)
            }
            ExprKind::Array { items, syntax } if *syntax != php_parser::ast::ArraySyntax::List => {
                self.try_ct_eval_array(items)
            }
            // `zend_try_ct_eval_magic_const`: all but a trait's `__CLASS__`.
            ExprKind::MagicConst(m) => self.ct_eval_magic_const(*m, e.span.line),
            // `zend_try_ct_eval_class_const`: of the class being compiled, or
            // of another one named (`ZEND_FETCH_CLASS_DEFAULT`).
            ExprKind::ClassConst {
                class,
                name: php_parser::ast::MemberName::Ident(cn),
            } => match &**class {
                php_parser::ast::ClassRef::Name(n) if self.refers_to_active_class(n) => {
                    self.active_class_const(&cn.name)
                }
                php_parser::ast::ClassRef::Name(n) => {
                    if n.kind == php_parser::ast::NameKind::Unqualified
                        && [&b"self"[..], b"parent", b"static"]
                            .iter()
                            .any(|w| n.name.eq_ignore_ascii_case(w))
                    {
                        return None;
                    }
                    let resolved = self.ns.resolve_class_name(n);
                    let lc = resolved
                        .strip_prefix(b"\\")
                        .unwrap_or(&resolved)
                        .to_ascii_lowercase();
                    (self.class_const.as_ref()?.0)(&lc, &cn.name, e.span.start)
                }
                php_parser::ast::ClassRef::Expr(_) => None,
            },
            _ => None,
        }
    }

    /// `zend_try_ct_eval_binary_op` while compiling an expression: the
    /// folded value, the diagnostics the operation raised raised now (C's
    /// `zend_error` while compiling, on the line being compiled).
    fn try_ct_eval_binary_op(&mut self, opcode: u8, a: &Value, b: &Value) -> Option<Value> {
        let (v, diagnostics) = ct_eval_binary_op(opcode, a, b, self.precision)?;
        self.raise_ct_diagnostics(diagnostics);
        Some(v)
    }

    /// `convert_to_string` of a constant while compiling: a float's text at
    /// the compile-time `precision` (`None` when that is not known), a
    /// NAN's "unexpected NAN value was coerced to string" and an array's
    /// "Array to string conversion" raised now.
    fn ct_to_zstr(&mut self, v: &Value) -> Option<ZStr> {
        if let Some(s) = const_to_zstr(v) {
            return Some(s);
        }
        let mut ctx = php_runtime::error::CollectingContext::new();
        match v.ty() {
            php_runtime::ty::DOUBLE => ctx.precision = Some(self.precision?),
            php_runtime::ty::ARRAY => {}
            _ => return None,
        }
        let s = v.to_zstr(&mut ctx).ok()?;
        self.raise_ct_diagnostics(ctx.diagnostics);
        Some(s)
    }

    /// Diagnostics of a compile-time evaluation, raised as compile-time
    /// warnings on the line being compiled.
    fn raise_ct_diagnostics(&mut self, diagnostics: Vec<php_runtime::error::Diagnostic>) {
        for d in diagnostics {
            self.record
                .warnings
                .push((i64::from(d.level.bits()), d.message, self.line));
        }
    }

    /// `zend_is_scope_known`: not in a closure (which may be rebound) nor a
    /// trait (whose `self` is the using class).
    fn scope_known(&self) -> bool {
        !self.in_closure && !self.in_trait
    }

    /// `class_name_refers_to_active_ce`: `self` where the scope is known,
    /// or the class's own name.
    fn refers_to_active_class(&self, n: &php_parser::ast::Name) -> bool {
        let Some(active) = &self.class_name else {
            return false;
        };
        if n.kind == php_parser::ast::NameKind::Unqualified && n.name.eq_ignore_ascii_case(b"self")
        {
            return self.scope_known();
        }
        if n.kind == php_parser::ast::NameKind::Unqualified
            && (n.name.eq_ignore_ascii_case(b"static") || n.name.eq_ignore_ascii_case(b"parent"))
        {
            return false;
        }
        let resolved = self.ns.resolve_class_name(n);
        let resolved = resolved.strip_prefix(b"\\").unwrap_or(&resolved);
        resolved.eq_ignore_ascii_case(active.as_bytes())
    }

    /// The value a fetch of the class's own constant `name` is substituted
    /// by (`zend_try_ct_eval_class_const`): declared so far, not deprecated,
    /// its expression folded to a scalar or a constant array.
    fn active_class_const(&self, name: &[u8]) -> Option<Value> {
        self.class_consts
            .borrow()
            .iter()
            .find(|c| c.name == name)
            .filter(|c| !c.deprecated)
            .and_then(|c| c.value.clone())
    }

    /// `zend_const_expr_to_zval` of a class constant's expression in the
    /// class being compiled, of declared type `ty`: the value its fetches
    /// are substituted by, when it folds to a scalar or a constant array
    /// (an integer a type takes only as a float made one,
    /// `zend_is_valid_default_value`). The declaration's constant takes this
    /// value (`decl_builder`), so that each literal substituted for a fetch
    /// is one more holder of the constant's array, as C's
    /// `ZVAL_COPY_OR_DUP` makes it (`debug_zval_dump` shows the count).
    #[must_use]
    pub fn class_const_value(&self, e: &Expr, ty: Option<&php_parser::ast::Type>) -> Option<Value> {
        let v = self.eval_const_expr(e)?;
        if !crate::compiler::ct_eval::substitutable(&v) {
            return None;
        }
        let v = match v.into_owned() {
            #[allow(clippy::cast_precision_loss)]
            php_runtime::Owned::Int(i) if ty.is_some_and(type_makes_int_float) => {
                Value::Float(i as f64)
            }
            // (Interned now, while it is the only holder: a literal would
            // otherwise intern a copy, `zend_insert_literal`.)
            php_runtime::Owned::Array(mut a) => {
                crate::compiler::intern_array_strings(&mut a);
                Value::Array(a)
            }
            other => Value::from(other),
        };
        // Opcache keeps the script: its arrays immutable (`zend_persist_zval`),
        // a `static` initializer's too.
        Some(if crate::zend_opcode::persist_immutable_literals_active() {
            crate::zend_opcode::persist_const_value(v)
        } else {
            v
        })
    }

    /// `zend_compile_assign` of `$v[dim] = expr` / `$v[] = expr`: the
    /// offset compiled, the fetch's temporary numbered (delayed), the value
    /// compiled (`$v[...] = $v` reads `$v` first, a `ZEND_QM_ASSIGN`), then
    /// `ZEND_ASSIGN_DIM` and its `OP_DATA`. (A nested dimension, which C
    /// fetches for writing with `ZEND_FETCH_DIM_W`, is not ported yet.)
    fn compile_assign_dim(
        &mut self,
        base: &Expr,
        index: Option<&Expr>,
        value: AssignSrc<'_>,
        line: u32,
    ) -> R<Znode> {
        let ExprKind::Var(VarName::Name(n)) = &base.kind else {
            return self.compile_assign_dim_nested(base, index, value);
        };
        // An auto global's element: the auto global fetched for writing
        // (`ZEND_FETCH_W`), as a deeper container is; `$this[...]`
        // (`ZEND_FETCH_THIS` into a `VAR`) too.
        if is_auto_global(&n.name) || &*n.name == b"this" {
            return self.compile_assign_dim_nested(base, index, value);
        }
        if !is_simple_cv(&n.name) {
            return Err(unsup());
        }
        let var = Znode::Cv(self.lookup_cv_w(&n.name));
        let dim = match index {
            Some(i) => numeric_dim(self.compile_expr(i)?),
            None => (Znode::Unused, None),
        };
        // `zend_delayed_emit_op`: the delayed `ZEND_FETCH_DIM_W`, which
        // becomes the `ZEND_ASSIGN_DIM`, is stamped now, with the line the
        // offset's compile left; the value compiled after does not move it.
        let dim_line = self.line;
        let r = self.get_temporary_variable();
        // `zend_compile_expr_with_potential_assign_to_self`.
        let expr = match value {
            AssignSrc::Node(n) => n,
            AssignSrc::Expr(Expr {
                kind: ExprKind::Var(VarName::Name(m)),
                ..
            }) if m.name == n.name => {
                let cv = Znode::Cv(self.lookup_cv_r(&m.name, line));
                self.emit_op(op::QM_ASSIGN, cv, Znode::Unused, true).1
            }
            AssignSrc::Expr(value) => self.compile_expr(value)?,
        };
        self.emit_assign_dim(op::ASSIGN_DIM, var, dim, r, expr, dim_line);
        Ok(Znode::Tmp(r))
    }

    /// The end of `zend_compile_assign` / `zend_compile_compound_assign` of
    /// an element: the delayed fetch re-emitted as `opcode`
    /// (`ZEND_ASSIGN_DIM`, `ZEND_ASSIGN_DIM_OP`) with the line it was
    /// delayed on (`dim_line`), then `zend_emit_op_data` on the line the
    /// value's compile left, which stays the current one.
    fn emit_assign_dim(
        &mut self,
        opcode: u8,
        var: Znode,
        dim: (Znode, Option<Value>),
        result: u32,
        expr: Znode,
        dim_line: u32,
    ) -> usize {
        let line = std::mem::replace(&mut self.line, dim_line);
        let (at, _) = self.emit_op(opcode, var, dim.0, false);
        self.numeric_dim_original(at, dim.1);
        (self.ops[at].result_type, self.ops[at].result) = (IS_TMP_VAR, result);
        self.line = line;
        self.emit_op(op::OP_DATA, expr, Znode::Unused, false);
        at
    }

    /// `zend_delayed_compile_var` for `BP_VAR_W` of an assignment's
    /// container: a compiled variable, `$this` where it exists, or a chain
    /// of `[dim]` and `->name` whose fetches (`ZEND_FETCH_DIM_W`,
    /// `ZEND_FETCH_OBJ_W`, each an `IS_VAR` numbered now) are delayed into
    /// `delayed`, their offsets compiled inner to outer.
    #[allow(clippy::cast_possible_truncation)]
    fn delayed_compile_var_w(
        &mut self,
        e: &Expr,
        delayed: &mut Vec<DelayedW>,
        mode: u8,
    ) -> R<Znode> {
        match &e.kind {
            ExprKind::Var(VarName::Name(n)) if is_simple_cv(&n.name) => {
                Ok(Znode::Cv(self.lookup_cv(&n.name)))
            }
            // `$this` (`zend_compile_simple_var`, not delayed):
            // `ZEND_FETCH_THIS`, an `IS_VAR`.
            ExprKind::Var(VarName::Name(n)) if &*n.name == b"this" => {
                self.line = e.span.line;
                let (at, _) = self.emit_op(op::FETCH_THIS, Znode::Unused, Znode::Unused, false);
                let r = self.get_temporary_variable();
                (self.ops[at].result_type, self.ops[at].result) = (crate::zend_op::IS_VAR, r);
                Ok(Znode::Var(r))
            }
            // An auto global (`zend_compile_simple_var_no_cv`, delayed):
            // fetched by its name, a literal, with `ZEND_FETCH_GLOBAL`.
            ExprKind::Var(VarName::Name(n)) if is_auto_global(&n.name) => {
                let name = Znode::Const(Value::Str(ZStr::from(&n.name[..])));
                // (`zend_compile_expr` of the name, a literal on this line.)
                self.line = e.span.line;
                Ok(self.delay_global_fetch(name, delayed, mode, e.span.line))
            }
            // `unset($GLOBALS->name)` (`zend_compile_simple_var`, not
            // delayed): `ZEND_FETCH_GLOBALS` into a `VAR`, an array, in which
            // there is no property to unset.
            _ if mode == FETCH_UNSET && is_globals_fetch(e) => {
                self.line = e.span.line;
                let (at, _) = self.emit_op(op::FETCH_GLOBALS, Znode::Unused, Znode::Unused, false);
                let r = self.get_temporary_variable();
                (self.ops[at].result_type, self.ops[at].result) = (crate::zend_op::IS_VAR, r);
                Ok(Znode::Var(r))
            }
            // `$$name` (delayed): the name compiled now, fetched in the
            // frame's symbol table.
            ExprKind::Var(VarName::Expr(name)) => {
                let (n, ext) = self.compile_var_name(name)?;
                // The op keeps the line the name compile left.
                let line = self.line;
                Ok(self.delay_var_fetch(n, ext, delayed, mode, line))
            }
            // `$GLOBALS[name]` (`zend_delayed_compile_dim`'s
            // `is_globals_fetch`): the global variable fetched by its name.
            ExprKind::Dim { base, index } if is_globals_fetch(base) => {
                // (`$GLOBALS[]`: "Cannot append to $GLOBALS", the old
                // compiler's error.)
                let Some(index) = index else {
                    return Err(unsup());
                };
                let name = self.compile_global_name(index)?;
                let line = self.line;
                Ok(self.delay_global_fetch(name, delayed, mode, line))
            }
            ExprKind::Dim { base, index } => {
                // `zend_delayed_compile_dim`.
                let var = self.delayed_compile_var_w(base, delayed, mode)?;
                if mode == FETCH_W {
                    mark_fetch_for_dim_write(delayed, &var);
                }
                let (dim, orig) = match index {
                    Some(i) => numeric_dim(self.compile_expr(i)?),
                    None => (Znode::Unused, None),
                };
                let result = self.get_temporary_variable();
                let opcode = [
                    op::FETCH_DIM_W,
                    op::FETCH_DIM_RW,
                    op::FETCH_DIM_FUNC_ARG,
                    op::FETCH_DIM_UNSET,
                ][mode as usize];
                // The op keeps the line the offset compile left
                // (`zend_delayed_compile_dim` compiles the offset then
                // emits).
                let line = self.line;
                delayed.push(DelayedW {
                    opcode,
                    op1: var,
                    op2: dim,
                    orig,
                    result,
                    line,
                    ext: 0,
                    sprop: None,
                });
                Ok(Znode::Var(result))
            }
            // `zend_delayed_compile_prop` of a computed name (`$o->$name`):
            // the name compiled after the object (a literal one made a
            // string, with its cache slots, as a written one).
            ExprKind::Prop {
                object,
                name: php_parser::ast::MemberName::Expr(name),
                nullsafe: false,
            } => {
                let var = self.delayed_prop_container(object, delayed, mode)?;
                let key = match self.compile_expr(name)? {
                    Znode::Const(v) => {
                        Znode::Const(Value::Str(self.ct_to_zstr(&v).ok_or_else(|| unsup())?))
                    }
                    k => k,
                };
                let result = self.get_temporary_variable();
                // The op keeps the line the name compile left.
                let line = self.line;
                delayed.push(DelayedW {
                    opcode: [
                        op::FETCH_OBJ_W,
                        op::FETCH_OBJ_RW,
                        op::FETCH_OBJ_FUNC_ARG,
                        op::FETCH_OBJ_UNSET,
                    ][mode as usize],
                    op1: var,
                    op2: key,
                    orig: None,
                    result,
                    line,
                    ext: 0,
                    sprop: None,
                });
                Ok(Znode::Var(result))
            }
            ExprKind::Prop {
                object,
                name: php_parser::ast::MemberName::Ident(id),
                nullsafe: false,
            } => {
                // `zend_delayed_compile_prop`.
                let var = self.delayed_prop_container(object, delayed, mode)?;
                let result = self.get_temporary_variable();
                // (`zend_compile_expr` of the name: its line the current one
                // from here on.)
                self.line = id.span.line;
                delayed.push(DelayedW {
                    opcode: [
                        op::FETCH_OBJ_W,
                        op::FETCH_OBJ_RW,
                        op::FETCH_OBJ_FUNC_ARG,
                        op::FETCH_OBJ_UNSET,
                    ][mode as usize],
                    op1: var,
                    op2: Znode::Const(Value::Str(ZStr::from(&id.name[..]))),
                    orig: None,
                    result,
                    // The name is compiled after the object, and the op keeps
                    // the line that compile left (`zend_compile_var_inner`
                    // resets to the name's line; `zend_delayed_compile_prop`
                    // then emits the op there).
                    line: id.span.line,
                    ext: 0,
                    sprop: None,
                });
                Ok(Znode::Var(result))
            }
            // `zend_compile_static_prop(..., delayed)`: the class reference
            // compiled now, the fetch (`ZEND_FETCH_STATIC_PROP_W` and its
            // kin, an `IS_VAR`) delayed.
            ExprKind::StaticProp { class, name, .. } => {
                let sp = self.compile_static_prop_delayed(class, name)?;
                let result = self.get_temporary_variable();
                let line = sp.line;
                delayed.push(DelayedW {
                    opcode: [
                        op::FETCH_STATIC_PROP_W,
                        op::FETCH_STATIC_PROP_RW,
                        op::FETCH_STATIC_PROP_FUNC_ARG,
                        op::FETCH_STATIC_PROP_UNSET,
                    ][mode as usize],
                    // (`A::$$name`: the name's operand.)
                    op1: sp
                        .name_node
                        .unwrap_or_else(|| Znode::Const(Value::Str(sp.name))),
                    op2: Znode::Unused,
                    orig: None,
                    result,
                    line,
                    ext: 0,
                    sprop: Some(sp.class),
                });
                Ok(Znode::Var(result))
            }
            // A call's result as the container (`zend_compile_var` of the
            // call, emitted now, its result a `VAR`), separated before it
            // is written through (`zend_separate_if_call_and_write`:
            // `ZEND_SEPARATE`, not for `BP_VAR_FUNC_ARG`). (A builtin's op
            // made a temporary: "Cannot use result of built-in function in
            // write context", the old compiler's error.)
            ExprKind::Call { .. }
            | ExprKind::MethodCall {
                nullsafe: false, ..
            }
            | ExprKind::StaticCall { .. }
            | ExprKind::Pipe { .. } => {
                self.func_arg = true;
                self.memoize_w = self.memoize_mode != 0;
                let n = self.compile_expr(e);
                self.func_arg = false;
                self.memoize_w = false;
                let v = match n? {
                    Znode::Var(v) => v,
                    // A special function's temporary as the container of
                    // an argument's fetch (`f(func_get_args()[0])`):
                    // `ZEND_FETCH_DIM_FUNC_ARG` reads it, or throws for a
                    // parameter taken by reference.
                    n @ (Znode::Tmp(_) | Znode::Const(_)) if mode == FETCH_FUNC_ARG => {
                        return Ok(n)
                    }
                    _ => {
                        return Err(cerr(
                            "Cannot use result of built-in function in write context",
                            e.span.line,
                        ))
                    }
                };
                if mode != FETCH_FUNC_ARG {
                    let (at, _) = self.emit_op(op::SEPARATE, Znode::Var(v), Znode::Unused, false);
                    (self.ops[at].result_type, self.ops[at].result) = (crate::zend_op::IS_VAR, v);
                }
                Ok(Znode::Var(v))
            }
            // `zend_delayed_compile_var` of a constant marked
            // `ZEND_CONST_OBJECT_FETCH` (`OBJ->p = v`, `A::C->p++`,
            // `unset(E::Case->value)`): fetched now, its result a `VAR`
            // (`zend_compile_const` / `zend_compile_class_const` for a
            // type that is not `BP_VAR_R`), a literal's value copied
            // (`ZEND_QM_ASSIGN`, intentionally into a `VAR`).
            ExprKind::Const(_) | ExprKind::ClassConst { .. }
                if std::ptr::from_ref(e) as usize == self.const_object =>
            {
                // (Not through `zend_compile_expr`: never memoized.)
                let memo = std::mem::replace(&mut self.memoize_mode, 0);
                let n = self.compile_expr(e);
                self.memoize_mode = memo;
                match n? {
                    Znode::Tmp(t) => {
                        let Some(last) = self.ops.last_mut().filter(|o| {
                            o.result_type == IS_TMP_VAR
                                && o.result == t
                                && matches!(o.opcode, op::FETCH_CONSTANT | op::FETCH_CLASS_CONSTANT)
                        }) else {
                            return Err(unsup());
                        };
                        last.result_type = crate::zend_op::IS_VAR;
                        Ok(Znode::Var(t))
                    }
                    n @ Znode::Const(_) => {
                        self.line = e.span.line;
                        let (at, _) = self.emit_op(op::QM_ASSIGN, n, Znode::Unused, false);
                        let r = self.get_temporary_variable();
                        (self.ops[at].result_type, self.ops[at].result) =
                            (crate::zend_op::IS_VAR, r);
                        Ok(Znode::Var(r))
                    }
                    n => Ok(n),
                }
            }
            // `zend_compile_var_inner`'s `ZEND_AST_ASSIGN_REF` (master,
            // GH-20628): `($x = &$y)->p = v`, the assignment compiled now,
            // its result (`ZEND_ASSIGN_REF`'s `VAR`, the reference) the
            // container, not dereferenced as a read's is.
            ExprKind::AssignRef { target, value } => {
                self.line = e.span.line;
                self.compile_assign_ref(target, RefSrc::Expr(value), e.span.line)
            }
            // `zend_compile_var_inner`'s default: an expression that is no
            // variable (a class constant's element passed to an unknown
            // callee) compiled as one for `BP_VAR_FUNC_ARG`. (For writing it
            // is a compile error: "Cannot use temporary expression in write
            // context".)
            _ if mode == FETCH_FUNC_ARG => self.compile_expr(e),
            ExprKind::Prop { nullsafe: true, .. } | ExprKind::MethodCall { nullsafe: true, .. } => {
                Err(cerr(
                    "Cannot take reference of a nullsafe chain",
                    e.span.line,
                ))
            }
            _ => Err(cerr(
                "Cannot use temporary expression in write context",
                e.span.line,
            )),
        }
    }

    /// `zend_compile_global_var` of `global $$name`: the name compiled (a
    /// literal made a string), then [`Self::compile_global_var_by_name`].
    fn compile_global_var_var(&mut self, name: &Expr, line: u32) -> R<()> {
        let name = match self.compile_expr(name)? {
            Znode::Const(v) => {
                Znode::Const(Value::Str(self.ct_to_zstr(&v).ok_or_else(|| unsup())?))
            }
            n => n,
        };
        self.compile_global_var_by_name(name, line)
    }

    /// `zend_compile_global_var` of a variable that is no compiled variable
    /// (`zend_try_compile_cv` fails: an auto global, `global $_SERVER` or
    /// `global $GLOBALS`, or `global $$name`), by its compiled `name`: the
    /// global fetched for writing by the name (`ZEND_FETCH_W` with
    /// `ZEND_FETCH_GLOBAL_LOCK`, which leaves the name to the next op), then
    /// `zend_emit_assign_ref_znode`: the variable of that name fetched for
    /// writing (`zend_compile_simple_var_no_cv`: `ZEND_FETCH_GLOBAL` for an
    /// auto global's literal name, else `ZEND_FETCH_LOCAL`, the frame's
    /// symbol table) and made a reference to it (`ZEND_ASSIGN_REF`, its
    /// result freed). For `$GLOBALS`, which is no variable of the global
    /// table, both fetches add a `GLOBALS` entry to it, made a reference to
    /// `null`.
    fn compile_global_var_by_name(&mut self, name: Znode, line: u32) -> R<()> {
        // (`zend_is_auto_global` counts `GLOBALS`, unlike [`is_auto_global`].)
        let target = match &name {
            Znode::Const(v)
                if v.as_str().is_some_and(|s| {
                    s.as_bytes() == b"GLOBALS" || is_auto_global(s.as_bytes())
                }) =>
            {
                ZEND_FETCH_GLOBAL
            }
            _ => ZEND_FETCH_LOCAL,
        };
        self.line = line;
        let fetch = |c: &mut Self, ext: u32| {
            let (at, _) = c.emit_op(op::FETCH_W, name.clone(), Znode::Unused, false);
            let r = c.get_temporary_variable();
            let o = &mut c.ops[at];
            (o.result_type, o.result, o.extended_value) = (crate::zend_op::IS_VAR, r, ext);
            r
        };
        let global = fetch(self, ZEND_FETCH_GLOBAL_LOCK);
        let var = fetch(self, target);
        let (at, _) = self.emit_op(op::ASSIGN_REF, Znode::Var(var), Znode::Var(global), false);
        let r = self.get_temporary_variable();
        (self.ops[at].result_type, self.ops[at].result) = (crate::zend_op::IS_VAR, r);
        self.do_free(&Znode::Var(r))
    }

    /// `zend_compile_simple_var_no_cv`'s delayed fetch of a global variable
    /// by `name` for [`Self::delayed_compile_var_w`]'s `mode`
    /// (`ZEND_FETCH_W` and its kin, `ZEND_FETCH_GLOBAL`), its `VAR`
    /// numbered now.
    fn delay_global_fetch(
        &mut self,
        name: Znode,
        delayed: &mut Vec<DelayedW>,
        mode: u8,
        line: u32,
    ) -> Znode {
        self.delay_var_fetch(name, ZEND_FETCH_GLOBAL, delayed, mode, line)
    }

    /// [`Self::delay_global_fetch`] in the table fetch type `ext` names
    /// (`ZEND_FETCH_LOCAL`: the frame's symbol table, `$$name`).
    fn delay_var_fetch(
        &mut self,
        name: Znode,
        ext: u32,
        delayed: &mut Vec<DelayedW>,
        mode: u8,
        line: u32,
    ) -> Znode {
        let result = self.get_temporary_variable();
        delayed.push(DelayedW {
            opcode: VAR_FETCH_W_OPS[mode as usize],
            op1: name,
            op2: Znode::Unused,
            orig: None,
            result,
            line,
            ext,
            sprop: None,
        });
        Znode::Var(result)
    }

    /// `zend_compile_simple_var_no_cv`'s name and fetch type of `$$name`:
    /// the name expression compiled (a literal made a string), and
    /// `ZEND_FETCH_GLOBAL` when it is an auto global's literal name, else
    /// `ZEND_FETCH_LOCAL` (the frame's symbol table).
    fn compile_var_name(&mut self, name: &Expr) -> R<(Znode, u32)> {
        let n = self.compile_global_name(name)?;
        let ext = match &n {
            Znode::Const(v) if v.as_str().is_some_and(|s| is_auto_global(s.as_bytes())) => {
                ZEND_FETCH_GLOBAL
            }
            _ => ZEND_FETCH_LOCAL,
        };
        Ok((n, ext))
    }

    /// The name of `$GLOBALS[index]` (`zend_compile_expr`, a literal one
    /// `convert_to_string`'d).
    fn compile_global_name(&mut self, index: &Expr) -> R<Znode> {
        Ok(match self.compile_expr(index)? {
            Znode::Const(v) => {
                Znode::Const(Value::Str(self.ct_to_zstr(&v).ok_or_else(|| unsup())?))
            }
            n => n,
        })
    }

    /// The object of `zend_delayed_compile_prop` for `BP_VAR_W`: `$this`
    /// (an unused operand where it exists), else the delayed container, a
    /// `ZEND_FETCH_DIM_W` producing it marked `ZEND_FETCH_DIM_OBJ`.
    fn delayed_prop_container(
        &mut self,
        object: &Expr,
        delayed: &mut Vec<DelayedW>,
        mode: u8,
    ) -> R<Znode> {
        if let ExprKind::Var(VarName::Name(n)) = &object.kind {
            if &*n.name == b"this" {
                if self.this_ok {
                    return Ok(Znode::Unused);
                }
                // Not guaranteed (`zend_delayed_compile_prop`):
                // `ZEND_FETCH_THIS` now, into a `VAR` for writing.
                self.line = object.span.line;
                let (at, _) = self.emit_op(op::FETCH_THIS, Znode::Unused, Znode::Unused, false);
                let r = self.get_temporary_variable();
                (self.ops[at].result_type, self.ops[at].result) = (crate::zend_op::IS_VAR, r);
                return Ok(Znode::Var(r));
            }
        }
        // `zend_mark_const_object_fetch`: a constant (through any
        // `[dim]`s) as the object.
        let mut root = object;
        while let ExprKind::Dim { base, .. } = &root.kind {
            root = base;
        }
        let saved = self.const_object;
        if matches!(root.kind, ExprKind::Const(_) | ExprKind::ClassConst { .. }) {
            self.const_object = std::ptr::from_ref(root) as usize;
        }
        let var = self.delayed_compile_var_w(object, delayed, mode);
        self.const_object = saved;
        let var = var?;
        if let (Some(d), Znode::Var(v)) = (delayed.last_mut(), &var) {
            if d.result == *v
                && matches!(
                    d.opcode,
                    op::FETCH_DIM_W
                        | op::FETCH_DIM_RW
                        | op::FETCH_DIM_FUNC_ARG
                        | op::FETCH_DIM_UNSET
                )
            {
                d.ext = ZEND_FETCH_DIM_OBJ;
            }
        }
        Ok(var)
    }

    /// `zend_delayed_compile_end`: the delayed fetches emitted in order,
    /// each with the line it was delayed on (`zend_delayed_emit_op`'s
    /// `init_op`). The line being compiled (`CG(zend_lineno)`) is left as it
    /// was: the oplines are only copied.
    fn emit_delayed_w(&mut self, delayed: Vec<DelayedW>) {
        let line = self.line;
        self.emit_delayed_w_ops(delayed);
        self.line = line;
    }

    fn emit_delayed_w_ops(&mut self, delayed: Vec<DelayedW>) {
        for d in delayed {
            if let Some(class) = d.sprop {
                // `zend_compile_static_prop`'s op: its cache slots, the
                // fetch flags in their low bits.
                let sp = match d.op1 {
                    Znode::Const(name) => DelayedStaticProp {
                        class,
                        name: name.as_str().cloned().unwrap_or_else(ZStr::empty),
                        name_node: None,
                        line: d.line,
                    },
                    node => DelayedStaticProp {
                        class,
                        name: ZStr::empty(),
                        name_node: Some(node),
                        line: d.line,
                    },
                };
                let at = self.emit_delayed_static_prop(sp, d.opcode);
                (self.ops[at].result_type, self.ops[at].result) =
                    (crate::zend_op::IS_VAR, d.result);
                self.ops[at].extended_value |= d.ext;
                continue;
            }
            self.line = d.line;
            let (at, _) = self.emit_op(d.opcode, d.op1, d.op2, false);
            self.numeric_dim_original(at, d.orig);
            (self.ops[at].result_type, self.ops[at].result) = (crate::zend_op::IS_VAR, d.result);
            if matches!(
                d.opcode,
                op::FETCH_OBJ_W | op::FETCH_OBJ_RW | op::FETCH_OBJ_FUNC_ARG | op::FETCH_OBJ_UNSET
            ) && self.ops[at].op2_type == IS_CONST
            {
                // `zend_alloc_cache_slots(3)` for a literal name, the fetch
                // flags in its low bits.
                let slot = self.alloc_kept_slots(3);
                self.ops[at].extended_value = slot | d.ext;
            } else {
                self.ops[at].extended_value = d.ext;
            }
        }
    }

    /// `zend_compile_assign` of `<container>[dim] = expr` where the
    /// container is itself fetched for writing (`$a[1][2] = ...`,
    /// `$this->p[] = ...`): the delayed fetches, the offset, the value
    /// (`$a[0][1] = $a` reads `$a` first), then the fetches, `ZEND_ASSIGN_DIM`
    /// on the last one's result and its `OP_DATA`.
    fn compile_assign_dim_nested(
        &mut self,
        base: &Expr,
        index: Option<&Expr>,
        value: AssignSrc<'_>,
    ) -> R<Znode> {
        let mut delayed = Vec::new();
        let var = self.delayed_compile_var_w(base, &mut delayed, FETCH_W)?;
        mark_fetch_for_dim_write(&mut delayed, &var);
        let dim = match index {
            Some(i) => numeric_dim(self.compile_expr(i)?),
            None => (Znode::Unused, None),
        };
        // (The line the delayed op is stamped with: see
        // [`Self::compile_assign_dim`].)
        let dim_line = self.line;
        let r = self.get_temporary_variable();
        let expr = match value {
            AssignSrc::Node(n) => n,
            AssignSrc::Expr(v) => {
                // `zend_compile_expr_with_potential_assign_to_self`.
                match (&v.kind, root_var_name(base)) {
                    (ExprKind::Var(VarName::Name(m)), Some(root))
                        if *m.name == *root && is_simple_cv(&m.name) =>
                    {
                        let cv = Znode::Cv(self.lookup_cv(&m.name));
                        self.emit_op(op::QM_ASSIGN, cv, Znode::Unused, true).1
                    }
                    // (`zend_compile_simple_var_no_cv` for `BP_VAR_R`: an
                    // auto global read now.)
                    (ExprKind::Var(VarName::Name(m)), Some(root))
                        if *m.name == *root && is_auto_global(&m.name) =>
                    {
                        let name = Znode::Const(Value::Str(ZStr::from(&m.name[..])));
                        self.compile_global_fetch(name, false, v.span.line)
                    }
                    (ExprKind::Var(VarName::Name(m)), Some(root))
                        if *m.name == *root && &*m.name != b"this" =>
                    {
                        return Err(unsup());
                    }
                    _ => self.compile_expr(v)?,
                }
            }
        };
        self.emit_delayed_w(delayed);
        self.emit_assign_dim(op::ASSIGN_DIM, var, dim, r, expr, dim_line);
        Ok(Znode::Tmp(r))
    }

    /// `zend_compile_assign` of `<container>->name = expr` where the
    /// container is fetched for writing (`$a[0]->p = ...`, `$o->a->b = ...`).
    /// `name_line` is the outer property name's line: the delayed opline is
    /// pushed right after the name compiles (`zend_delayed_emit_op`), and
    /// `zend_delayed_compile_end`'s `memcpy` carries that `lineno` through
    /// the value compile, so the `ZEND_ASSIGN_OBJ` keeps it.
    fn compile_assign_obj_nested(
        &mut self,
        object: &Expr,
        name: &[u8],
        value: AssignSrc<'_>,
        name_line: u32,
    ) -> R<Znode> {
        let mut delayed = Vec::new();
        let var = self.delayed_prop_container(object, &mut delayed, FETCH_W)?;
        let r = self.get_temporary_variable();
        let expr = match value {
            AssignSrc::Node(n) => n,
            AssignSrc::Expr(v) => self.compile_expr(v)?,
        };
        self.emit_delayed_w(delayed);
        self.line = name_line;
        let (at, _) = self.emit_op(
            op::ASSIGN_OBJ,
            var,
            Znode::Const(Value::Str(ZStr::from(name))),
            false,
        );
        (self.ops[at].result_type, self.ops[at].result) = (IS_TMP_VAR, r);
        let slot = self.alloc_kept_slots(3);
        self.ops[at].extended_value = slot;
        self.emit_op(op::OP_DATA, expr, Znode::Unused, false);
        Ok(Znode::Tmp(r))
    }

    /// `zend_compile_compound_assign` of `<container>[dim] op= expr`: the
    /// container fetched for `BP_VAR_RW` (delayed), the offset, the value
    /// (`$a[0] .= $a` reads `$a` first), then `ZEND_ASSIGN_DIM_OP` (the
    /// operator's opcode in `extended_value`) and its `OP_DATA`.
    fn compile_compound_assign_dim(
        &mut self,
        base: &Expr,
        index: Option<&Expr>,
        value: &Expr,
        opcode: u8,
    ) -> R<Znode> {
        let mut delayed = Vec::new();
        let var = match &base.kind {
            ExprKind::Var(VarName::Name(n)) if is_simple_cv(&n.name) => {
                Znode::Cv(self.lookup_cv(&n.name))
            }
            // `$this` (`zend_compile_simple_var`'s `ZEND_FETCH_THIS`, not
            // delayed), an auto global, `$$name`, or a deeper container.
            _ => self.delayed_compile_var_w(base, &mut delayed, FETCH_RW)?,
        };
        let dim = match index {
            Some(i) => numeric_dim(self.compile_expr(i)?),
            None => (Znode::Unused, None),
        };
        // (The line the delayed op is stamped with: see
        // [`Self::compile_assign_dim`].)
        let dim_line = self.line;
        let r = self.get_temporary_variable();
        let expr = match (&value.kind, root_var_name(base)) {
            (ExprKind::Var(VarName::Name(m)), Some(root))
                if *m.name == *root && is_simple_cv(&m.name) =>
            {
                let cv = Znode::Cv(self.lookup_cv(&m.name));
                self.emit_op(op::QM_ASSIGN, cv, Znode::Unused, true).1
            }
            (ExprKind::Var(VarName::Name(m)), Some(root))
                if *m.name == *root && is_auto_global(&m.name) =>
            {
                let name = Znode::Const(Value::Str(ZStr::from(&m.name[..])));
                self.compile_global_fetch(name, false, value.span.line)
            }
            (ExprKind::Var(VarName::Name(m)), Some(root))
                if *m.name == *root && &*m.name != b"this" =>
            {
                return Err(unsup());
            }
            _ => self.compile_expr(value)?,
        };
        self.emit_delayed_w(delayed);
        let at = self.emit_assign_dim(op::ASSIGN_DIM_OP, var, dim, r, expr, dim_line);
        self.ops[at].extended_value = u32::from(opcode);
        Ok(Znode::Tmp(r))
    }

    /// `zend_compile_compound_assign` of `<object>->name op= expr`:
    /// `ZEND_ASSIGN_OBJ_OP` (the operator's opcode in `extended_value`, the
    /// three cache slots in its `OP_DATA`'s).
    fn compile_compound_assign_obj(
        &mut self,
        object: &Expr,
        name: &php_parser::ast::MemberName,
        value: &Expr,
        opcode: u8,
    ) -> R<Znode> {
        let mut delayed = Vec::new();
        let var = match &object.kind {
            ExprKind::Var(VarName::Name(n)) if is_simple_cv(&n.name) => {
                Znode::Cv(self.lookup_cv(&n.name))
            }
            // `$this`: unused where it exists, else `ZEND_FETCH_THIS`
            // (`zend_delayed_compile_prop`).
            ExprKind::Var(VarName::Name(n)) if &*n.name == b"this" => {
                self.delayed_prop_container(object, &mut delayed, FETCH_RW)?
            }
            ExprKind::Var(_) => return Err(unsup()),
            _ => self.delayed_prop_container(object, &mut delayed, FETCH_RW)?,
        };
        // `zend_delayed_compile_prop`: the name compiled after the object
        // (a literal one made a string, with its three cache slots).
        let key = match name {
            php_parser::ast::MemberName::Ident(id) => {
                self.line = id.span.line;
                Znode::Const(Value::Str(ZStr::from(&id.name[..])))
            }
            php_parser::ast::MemberName::Expr(n) => match self.compile_expr(n)? {
                Znode::Const(v) => {
                    Znode::Const(Value::Str(self.ct_to_zstr(&v).ok_or_else(|| unsup())?))
                }
                k => k,
            },
        };
        // `zend_delayed_emit_op`: the delayed fetch, which becomes the
        // `ZEND_ASSIGN_OBJ_OP`, is stamped with the line the name's compile
        // left; its `OP_DATA` with the line the value's did.
        let name_line = self.line;
        let r = self.get_temporary_variable();
        let expr = self.compile_expr(value)?;
        self.emit_delayed_w(delayed);
        let data_line = std::mem::replace(&mut self.line, name_line);
        let slots = matches!(key, Znode::Const(_));
        let (at, _) = self.emit_op(op::ASSIGN_OBJ_OP, var, key, false);
        self.line = data_line;
        (self.ops[at].result_type, self.ops[at].result) = (IS_TMP_VAR, r);
        self.ops[at].extended_value = u32::from(opcode);
        let slot = if slots { self.alloc_kept_slots(3) } else { 0 };
        let (data, _) = self.emit_op(op::OP_DATA, expr, Znode::Unused, false);
        self.ops[data].extended_value = slot;
        Ok(Znode::Tmp(r))
    }

    /// `zend_compile_memoized_expr`: under [`MEMOIZE_COMPILE`] the
    /// expression compiled as usual, a temporary result copied
    /// (`ZEND_COPY_TMP`) and the copy remembered; under [`MEMOIZE_FETCH`]
    /// the remembered node.
    fn compile_memoized_expr(&mut self, e: &Expr) -> R<Znode> {
        let key = std::ptr::from_ref(e);
        // (`zend_compile_var_inner`: a call or a pipe compiled as a
        // variable is memoized for `BP_VAR_W`, its result a `VAR`.)
        let var = std::mem::take(&mut self.memoize_w);
        if self.memoize_mode == MEMOIZE_FETCH {
            return self
                .memoized
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, n)| n.clone())
                .ok_or_else(|| unsup());
        }
        let mode = std::mem::replace(&mut self.memoize_mode, 0);
        let fa = std::mem::replace(&mut self.func_arg, var);
        let r = self.compile_expr(e);
        self.func_arg = fa;
        self.memoize_mode = mode;
        let r = r?;
        let memo = match &r {
            Znode::Tmp(_) => self.emit_op(op::COPY_TMP, r.clone(), Znode::Unused, true).1,
            // `zend_emit_op(&memoized_result, ZEND_COPY_TMP, result, NULL)`:
            // a `VAR`'s copy is a `VAR`.
            Znode::Var(_) => {
                let (at, n) = self.emit_op(op::COPY_TMP, r.clone(), Znode::Unused, true);
                let Znode::Tmp(t) = n else {
                    return Err(unsup());
                };
                self.ops[at].result_type = crate::zend_op::IS_VAR;
                Znode::Var(t)
            }
            n => n.clone(),
        };
        self.memoized.push((key, memo));
        Ok(r)
    }

    /// `zend_compile_assign_coalesce` (`$v ??= expr`): the target read
    /// for `BP_VAR_IS` with its offsets memoized, `ZEND_COALESCE`, the
    /// default, the target compiled again for writing with the memoized
    /// offsets and assigned, the assignment's value copied into the
    /// result; memoized temporaries freed on the path that skipped them.
    fn compile_assign_coalesce(&mut self, target: &Expr, default: &Expr, line: u32) -> R<Znode> {
        // (`$GLOBALS[name]` and an auto global are assigned as variables
        // are, `is_global_var_fetch`: fetched by name for writing, then
        // `ZEND_ASSIGN`.)
        let global = is_global_var_fetch(target) || is_var_by_name(target);
        let simple = match &target.kind {
            ExprKind::Var(VarName::Name(n)) if is_simple_cv(&n.name) => true,
            // An auto global, or `$$name` (`zend_compile_simple_var_no_cv`:
            // the name is memoized, so it is evaluated once).
            ExprKind::Var(_) if global => false,
            ExprKind::Dim { .. }
            | ExprKind::Prop {
                nullsafe: false, ..
            } => false,
            // A static property (`zend_compile_static_prop`): a class or a
            // name given by an expression is memoized, so it is evaluated
            // once; the `ZEND_FETCH_CLASS` of it is emitted for each fetch.
            ExprKind::StaticProp { .. } => false,
            ExprKind::Var(VarName::Name(n)) if &*n.name == b"this" => {
                return Err(cerr("Cannot re-assign $this", target.span.line));
            }
            _ => return Err(unsup()),
        };
        let orig_mode = std::mem::replace(&mut self.memoize_mode, MEMOIZE_COMPILE);
        let orig_memo = std::mem::take(&mut self.memoized);
        let r = (|| {
            let is_node = match &target.kind {
                _ if simple => self.compile_expr_var_cv(target)?,
                ExprKind::Var(VarName::Name(n)) => self.compile_global_fetch(
                    Znode::Const(Value::Str(ZStr::from(&n.name[..]))),
                    true,
                    target.span.line,
                ),
                // `$$name`: `ZEND_FETCH_IS` by the memoized name.
                ExprKind::Var(VarName::Expr(name)) => {
                    let (n, ext) = self.compile_var_name(name)?;
                    self.compile_var_fetch(n, ext, true, target.span.line)
                }
                // `zend_compile_static_prop(BP_VAR_IS)`.
                ExprKind::StaticProp { class, name, .. } => {
                    let at = self.compile_static_prop(class, name, op::FETCH_STATIC_PROP_IS)?;
                    let r = self.get_temporary_variable();
                    (self.ops[at].result_type, self.ops[at].result) = (IS_TMP_VAR, r);
                    Znode::Tmp(r)
                }
                _ => self.compile_fetch_chain(target, true, None)?.0,
            };
            let coalesce_opnum = self.ops.len();
            self.line = line;
            let (_, result) = self.emit_op(op::COALESCE, is_node, Znode::Unused, true);
            self.memoize_mode = 0;
            let default_node = match (&target.kind, &default.kind) {
                (ExprKind::Dim { .. }, ExprKind::Var(VarName::Name(m)))
                    if root_var_name(target).is_some_and(|root| *m.name == *root) =>
                {
                    if !is_simple_cv(&m.name) {
                        return Err(unsup());
                    }
                    let cv = Znode::Cv(self.lookup_cv(&m.name));
                    self.emit_op(op::QM_ASSIGN, cv, Znode::Unused, true).1
                }
                _ => self.compile_expr(default)?,
            };
            self.memoize_mode = MEMOIZE_FETCH;
            let assign = match &target.kind {
                // `zend_compile_var(BP_VAR_W)`'s `ZEND_FETCH_STATIC_PROP_W`
                // made `ZEND_ASSIGN_STATIC_PROP` (its result a temporary),
                // the default in its `OP_DATA`.
                ExprKind::StaticProp { class, name, .. } => {
                    let d = self.compile_static_prop_delayed(class, name)?;
                    let r = self.get_temporary_variable();
                    let o = self.emit_delayed_static_prop(d, op::ASSIGN_STATIC_PROP);
                    (self.ops[o].result_type, self.ops[o].result) = (IS_TMP_VAR, r);
                    self.emit_op(op::OP_DATA, default_node, Znode::Unused, false);
                    Znode::Tmp(r)
                }
                _ if global => {
                    let mut delayed = Vec::new();
                    let var = self.delayed_compile_var_w(target, &mut delayed, FETCH_W)?;
                    self.emit_delayed_w(delayed);
                    self.line = line;
                    self.emit_op(op::ASSIGN, var, default_node, true).1
                }
                ExprKind::Dim { base, index } => {
                    self.compile_assign_dim_nested_value(base, index.as_deref(), default_node)?
                }
                ExprKind::Prop {
                    object,
                    name: php_parser::ast::MemberName::Ident(id),
                    ..
                } => self.compile_assign_obj_value(object, &id.name, default_node, line)?,
                // `$o->{expr} ??= ...`: the name is the memoized one
                // (`zend_delayed_compile_prop` under `ZEND_MEMOIZE_FETCH`),
                // a literal with its three cache slots.
                ExprKind::Prop {
                    object,
                    name: php_parser::ast::MemberName::Expr(name),
                    ..
                } => {
                    let mut delayed = Vec::new();
                    let var = match &object.kind {
                        ExprKind::Var(VarName::Name(n)) if is_simple_cv(&n.name) => {
                            Znode::Cv(self.lookup_cv(&n.name))
                        }
                        _ => self.delayed_prop_container(object, &mut delayed, FETCH_W)?,
                    };
                    let key = match self.compile_expr(name)? {
                        Znode::Const(v) => {
                            Znode::Const(Value::Str(self.ct_to_zstr(&v).ok_or_else(|| unsup())?))
                        }
                        k => k,
                    };
                    let r = self.get_temporary_variable();
                    self.emit_delayed_w(delayed);
                    self.line = line;
                    let slots = matches!(key, Znode::Const(_));
                    let (at, _) = self.emit_op(op::ASSIGN_OBJ, var, key, false);
                    (self.ops[at].result_type, self.ops[at].result) = (IS_TMP_VAR, r);
                    if slots {
                        let slot = self.alloc_kept_slots(3);
                        self.ops[at].extended_value = slot;
                    }
                    self.emit_op(op::OP_DATA, default_node, Znode::Unused, false);
                    Znode::Tmp(r)
                }
                _ => {
                    let cv = self.compile_expr_var_cv(target)?;
                    self.line = line;
                    self.emit_op(op::ASSIGN, cv, default_node, true).1
                }
            };
            self.memoize_mode = 0;
            let (at, _) = self.emit_op(op::QM_ASSIGN, assign, Znode::Unused, false);
            let Znode::Tmp(t) = result else {
                return Err(unsup());
            };
            (self.ops[at].result_type, self.ops[at].result) = (IS_TMP_VAR, t);
            let frees: Vec<Znode> = self
                .memoized
                .iter()
                .filter(|(_, n)| matches!(n, Znode::Tmp(_) | Znode::Var(_)))
                .map(|(_, n)| n.clone())
                .collect();
            if frees.is_empty() {
                self.update_jump_target_to_next(coalesce_opnum);
            } else {
                let jump = self.emit_jump(0);
                self.update_jump_target_to_next(coalesce_opnum);
                for n in frees {
                    self.emit_op(op::FREE, n, Znode::Unused, false);
                }
                self.update_jump_target_to_next(jump);
            }
            Ok(result)
        })();
        self.memoize_mode = orig_mode;
        self.memoized = orig_memo;
        r
    }

    /// A simple variable's compiled-variable node.
    fn compile_expr_var_cv(&mut self, e: &Expr) -> R<Znode> {
        match &e.kind {
            ExprKind::Var(VarName::Name(n)) if is_simple_cv(&n.name) => {
                Ok(Znode::Cv(self.lookup_cv_w(&n.name)))
            }
            _ => Err(unsup()),
        }
    }

    /// The write half of `zend_compile_assign_coalesce` for `[dim]`: the
    /// container fetched for writing (delayed), the offset, then the
    /// fetches and `ZEND_ASSIGN_DIM` with `value` in its `OP_DATA`.
    fn compile_assign_dim_nested_value(
        &mut self,
        base: &Expr,
        index: Option<&Expr>,
        value: Znode,
    ) -> R<Znode> {
        let mut delayed = Vec::new();
        let var = self.delayed_compile_var_w(base, &mut delayed, FETCH_W)?;
        mark_fetch_for_dim_write(&mut delayed, &var);
        let dim = match index {
            Some(i) => numeric_dim(self.compile_expr(i)?),
            None => (Znode::Unused, None),
        };
        // (`zend_compile_var(BP_VAR_W)` under `ZEND_MEMOIZE_FETCH`: the
        // fetch is emitted with the line the offset left, then made
        // `ZEND_ASSIGN_DIM`; its `OP_DATA` follows on the same line.)
        let r = self.get_temporary_variable();
        self.emit_delayed_w(delayed);
        let (at, _) = self.emit_op(op::ASSIGN_DIM, var, dim.0, false);
        self.numeric_dim_original(at, dim.1);
        (self.ops[at].result_type, self.ops[at].result) = (IS_TMP_VAR, r);
        self.emit_op(op::OP_DATA, value, Znode::Unused, false);
        Ok(Znode::Tmp(r))
    }

    /// The write half of `zend_compile_assign_coalesce` for `->name`.
    fn compile_assign_obj_value(
        &mut self,
        object: &Expr,
        name: &[u8],
        value: Znode,
        line: u32,
    ) -> R<Znode> {
        let mut delayed = Vec::new();
        let var = match &object.kind {
            ExprKind::Var(VarName::Name(n)) if is_simple_cv(&n.name) => {
                Znode::Cv(self.lookup_cv(&n.name))
            }
            _ => self.delayed_prop_container(object, &mut delayed, FETCH_W)?,
        };
        let r = self.get_temporary_variable();
        self.emit_delayed_w(delayed);
        self.line = line;
        let (at, _) = self.emit_op(
            op::ASSIGN_OBJ,
            var,
            Znode::Const(Value::Str(ZStr::from(name))),
            false,
        );
        (self.ops[at].result_type, self.ops[at].result) = (IS_TMP_VAR, r);
        let slot = self.alloc_kept_slots(3);
        self.ops[at].extended_value = slot;
        self.emit_op(op::OP_DATA, value, Znode::Unused, false);
        Ok(Znode::Tmp(r))
    }

    /// Makes the class `name` op2 of the `ZEND_INSTANCEOF` at `at`: its
    /// name and the lower case as literals, a cache slot.
    fn set_instanceof_name(&mut self, at: usize, name: &[u8]) {
        let lit = self.add_literal(Value::Str(ZStr::from(name)));
        self.add_literal(Value::Str(ZStr::from(name.to_ascii_lowercase())));
        let slot = self.alloc_kept_slots(1);
        let o = &mut self.ops[at];
        (o.op2_type, o.op2) = (IS_CONST, lit);
        o.extended_value = slot;
    }

    /// `zend_compile_class_ref` (`ZEND_FETCH_CLASS_EXCEPTION`): a name
    /// (resolved), `self`/`parent`/`static` (their fetch type), or an
    /// expression's `ZEND_FETCH_CLASS` (an `IS_VAR`).
    fn compile_class_ref(&mut self, class: &php_parser::ast::ClassRef) -> R<ClassNode> {
        self.compile_class_ref_flags(class, ZEND_FETCH_CLASS_EXCEPTION)
    }

    /// The op of a unary plus (`sign` 1) or minus (-1) that is not folded:
    /// `MUL` by ±1 (`zend_compile_unary_pm`); in a constant expression
    /// `0 + x` or `-1 * x` (`zend_ast_evaluate`).
    fn emit_unary_pm(&mut self, n: Znode, sign: i64) -> Znode {
        let (opcode, a, b) = if !self.const_expr {
            (op::MUL, n, Znode::Const(Value::Int(sign)))
        } else if sign < 0 {
            (op::MUL, Znode::Const(Value::Int(-1)), n)
        } else {
            (op::ADD, Znode::Const(Value::Int(0)), n)
        };
        self.emit_op(opcode, a, b, true).1
    }

    /// [`Self::compile_class_ref`] of the class of a static property or a
    /// static call (`zend_compile_static_prop`, `zend_compile_static_call`:
    /// `zend_short_circuiting_mark_inner(class_ast)`): a nullsafe chain in
    /// it short-circuits the whole access (`$a?->b()::$c` is null).
    fn compile_class_ref_chain(&mut self, class: &php_parser::ast::ClassRef) -> R<ClassNode> {
        if let php_parser::ast::ClassRef::Expr(e) = class {
            self.class_ref_inner = is_short_circuited_kind(e);
        }
        let r = self.compile_class_ref(class);
        self.class_ref_inner = false;
        r
    }

    /// [`Self::compile_class_ref`] with `fetch_flags` (a class expression's
    /// `ZEND_FETCH_CLASS` op1).
    fn compile_class_ref_flags(
        &mut self,
        class: &php_parser::ast::ClassRef,
        fetch_flags: u32,
    ) -> R<ClassNode> {
        match class {
            php_parser::ast::ClassRef::Name(n) => {
                let fetch_type = if n.kind == php_parser::ast::NameKind::Unqualified {
                    match n.name.to_ascii_lowercase().as_slice() {
                        b"self" => ZEND_FETCH_CLASS_SELF,
                        b"parent" => ZEND_FETCH_CLASS_PARENT,
                        b"static" => ZEND_FETCH_CLASS_STATIC,
                        _ => 0,
                    }
                } else {
                    0
                };
                if fetch_type == 0 {
                    return Ok(ClassNode::Name(self.plain_class_name(n)?));
                }
                // (`zend_ensure_valid_class_fetch_type`: an error only where
                // the scope is known, which a closure's is not: it may be
                // bound to a class.)
                // (Nor is it known in a file's own code, which runs in
                // the scope of what includes or evaluates it: the error is
                // the fetch's, at run time.)
                if self.class_lc.is_none()
                    && fetch_type != ZEND_FETCH_CLASS_STATIC
                    && !self.in_closure
                    && !self.function_name.is_empty()
                    && !self.const_expr
                {
                    return Err(unsup());
                }
                Ok(ClassNode::Fetch(fetch_type))
            }
            php_parser::ast::ClassRef::Expr(e) => {
                self.sc_inner = std::mem::take(&mut self.class_ref_inner);
                let node = self.compile_expr(e)?;
                // `zend_compile_class_ref` of a constant expression
                // (`(self::class)::m()`, `'A'::$p`): the class it names,
                // fully qualified (`ZEND_NAME_FQ`), or `self`, `parent`,
                // `static` (`zend_get_class_fetch_type`). ("Illegal class
                // name" for a constant that is no string: the old
                // compiler's error.)
                if let Znode::Const(v) = &node {
                    let Some(name) = v.as_str() else {
                        return Err(cerr("Illegal class name", e.span.line));
                    };
                    let bytes = name.as_bytes();
                    let lc = bytes.to_ascii_lowercase();
                    let (kind, name) = if matches!(lc.as_slice(), b"self" | b"parent" | b"static") {
                        (php_parser::ast::NameKind::Unqualified, bytes.to_vec())
                    } else {
                        (
                            php_parser::ast::NameKind::FullyQualified,
                            bytes.strip_prefix(b"\\").unwrap_or(bytes).to_vec(),
                        )
                    };
                    let named = php_parser::ast::ClassRef::Name(php_parser::ast::Name {
                        kind,
                        name,
                        span: e.span,
                    });
                    return self.compile_class_ref_flags(&named, fetch_flags);
                }
                // (`ZEND_FETCH_CLASS` on the line the expression's compile
                // left: `zend_compile_class_ref` sets none.)
                let (at, _) = self.emit_op(op::FETCH_CLASS, Znode::Unused, node, false);
                let r = self.get_temporary_variable();
                let o = &mut self.ops[at];
                o.op1 = fetch_flags;
                (o.result_type, o.result) = (crate::zend_op::IS_VAR, r);
                Ok(ClassNode::Var(r))
            }
        }
    }

    /// `zend_compile_static_prop`: the class reference, then the fetch
    /// (`opcode`) with the name in `op1` (three cache slots) and the class
    /// in `op2` (a class-name literal, an unused fetch type, or the
    /// `ZEND_FETCH_CLASS` result); the op's index (its result unset).
    fn compile_static_prop(
        &mut self,
        class: &php_parser::ast::ClassRef,
        name: &VarName,
        opcode: u8,
    ) -> R<usize> {
        let at = self.compile_static_prop_delayed(class, name)?;
        Ok(self.emit_delayed_static_prop(at, opcode))
    }

    /// The first half of [`Self::compile_static_prop`] (`zend_delayed_emit_op`):
    /// the class reference compiled, the name checked; the delayed op's
    /// parts kept until [`Self::emit_delayed_static_prop`].
    fn compile_static_prop_delayed(
        &mut self,
        class: &php_parser::ast::ClassRef,
        name: &VarName,
    ) -> R<DelayedStaticProp> {
        let class = self.compile_class_ref_chain(class)?;
        // (`A::$$name`: the name compiled after the class; read by
        // `ZEND_FETCH_STATIC_PROP_R`/`_IS` only for now.)
        let (id_name, name_node) = match name {
            VarName::Name(id) => {
                // (`zend_compile_expr` of the name, a literal on its line.)
                self.line = id.span.line;
                (ZStr::from(&id.name[..]), None)
            }
            VarName::Expr(e) => match self.compile_expr(e)? {
                Znode::Const(v) => (self.ct_to_zstr(&v).ok_or_else(|| unsup())?, None),
                n => (ZStr::empty(), Some(n)),
            },
        };
        Ok(DelayedStaticProp {
            name_node,
            class,
            name: id_name,
            line: self.line,
        })
    }

    /// The second half of [`Self::compile_static_prop`]: the op emitted
    /// with the line it was delayed on, the current line left as it is
    /// (`zend_delayed_compile_end`).
    fn emit_delayed_static_prop(&mut self, d: DelayedStaticProp, opcode: u8) -> usize {
        let line = std::mem::replace(&mut self.line, d.line);
        let (at, _) = self.emit_op(
            opcode,
            d.name_node
                .unwrap_or_else(|| Znode::Const(Value::Str(d.name))),
            Znode::Unused,
            false,
        );
        self.line = line;
        self.ops[at].extended_value = self.alloc_kept_slots(3);
        match d.class {
            ClassNode::Name(n) => {
                let lit = self.add_literal(Value::Str(ZStr::from(&n[..])));
                self.add_literal(Value::Str(ZStr::from(n.to_ascii_lowercase())));
                (self.ops[at].op2_type, self.ops[at].op2) = (IS_CONST, lit);
            }
            ClassNode::Fetch(t) => (self.ops[at].op2_type, self.ops[at].op2) = (IS_UNUSED, t),
            ClassNode::Var(v) => {
                (self.ops[at].op2_type, self.ops[at].op2) = (crate::zend_op::IS_VAR, v)
            }
        }
        at
    }

    /// `zend_try_ct_eval_magic_const` outside a class: `__LINE__`, the
    /// file and its directory, the function's name for `__FUNCTION__` and
    /// `__METHOD__`, and the empty string for the others.
    fn ct_eval_magic_const(&self, m: php_parser::ast::MagicConst, line: u32) -> Option<Value> {
        use php_parser::ast::MagicConst;
        Some(match m {
            MagicConst::Line => Value::Int(i64::from(line)),
            MagicConst::File => Value::Str(self.filename.clone()?),
            MagicConst::Dir => Value::Str(ZStr::from(crate::compiler::dirname(
                self.filename.as_ref()?.as_bytes(),
            ))),
            MagicConst::Function if self.function_const.is_some() => {
                Value::Str(self.function_const.clone().unwrap_or_else(ZStr::empty))
            }
            MagicConst::Function => Value::Str(self.function_name.clone()),
            MagicConst::Method if self.method_const.is_some() => {
                Value::Str(self.method_const.clone().unwrap_or_else(ZStr::empty))
            }
            MagicConst::Method => match &self.class_name {
                // `Class::method` in a method (a closure's is its own name).
                Some(c) if !self.function_name.is_empty() && !self.in_closure => {
                    Value::Str(ZStr::from_message(&format!(
                        "{}::{}",
                        c.to_string_lossy(),
                        self.function_name.to_string_lossy()
                    )))
                }
                _ => Value::Str(self.function_name.clone()),
            },
            // (A trait's: the using class, found at run time.)
            MagicConst::Class if self.in_trait => return None,
            MagicConst::Class => Value::Str(self.class_name.clone().unwrap_or_else(ZStr::empty)),
            MagicConst::Trait if self.in_trait => {
                Value::Str(self.class_name.clone().unwrap_or_else(ZStr::empty))
            }
            MagicConst::Namespace => Value::Str(
                self.ns
                    .current
                    .as_deref()
                    .map_or_else(ZStr::empty, ZStr::from),
            ),
            // `CG(context).active_property_info_name`: the property whose
            // hook, default value or attributes are being compiled.
            MagicConst::Property => Value::Str(self.prop_name.clone().unwrap_or_else(ZStr::empty)),
            MagicConst::Trait => Value::Str(ZStr::empty()),
        })
    }

    /// `zend_compile_assign` of `$v->name = expr` (a compiled variable,
    /// not `$this`): the value compiled after the delayed fetch's
    /// temporary, then `ZEND_ASSIGN_OBJ` (the name a literal, three cache
    /// slots) and its `OP_DATA`.
    fn compile_assign_obj(
        &mut self,
        object: &Expr,
        name: &[u8],
        value: AssignSrc<'_>,
        name_line: u32,
    ) -> R<Znode> {
        let ExprKind::Var(VarName::Name(n)) = &object.kind else {
            return self.compile_assign_obj_nested(object, name, value, name_line);
        };
        let var = if &*n.name == b"this" && self.this_ok {
            Znode::Unused
        } else if &*n.name == b"this" {
            // Not guaranteed: `ZEND_FETCH_THIS` into a `VAR`, as any
            // container that is not a compiled variable.
            return self.compile_assign_obj_nested(object, name, value, name_line);
        } else if !is_simple_cv(&n.name) {
            return Err(unsup());
        } else {
            Znode::Cv(self.lookup_cv(&n.name))
        };
        let r = self.get_temporary_variable();
        let expr = match value {
            AssignSrc::Node(n) => n,
            AssignSrc::Expr(value) => self.compile_expr(value)?,
        };
        // `zend_delayed_compile_prop` compiles the name with
        // `zend_compile_expr`, then pushes the opline with
        // `zend_delayed_emit_op`, whose `init_op` stamps `CG(zend_lineno)`
        // — the name's line. `zend_delayed_compile_end` re-emits it with a
        // `memcpy` of the whole `zend_op`, so the `ZEND_ASSIGN_OBJ` keeps
        // the push-time (name's) line even though the value compiled after
        // the push moved the cursor on.
        self.line = name_line;
        let (at, _) = self.emit_op(
            op::ASSIGN_OBJ,
            var,
            Znode::Const(Value::Str(ZStr::from(name))),
            false,
        );
        (self.ops[at].result_type, self.ops[at].result) = (IS_TMP_VAR, r);
        let slot = self.alloc_kept_slots(3);
        self.ops[at].extended_value = slot;
        self.emit_op(op::OP_DATA, expr, Znode::Unused, false);
        Ok(Znode::Tmp(r))
    }

    /// `zend_compile_assign` of a variable, `$v[dim]` or `$v->name` (the
    /// value an expression, or a node already compiled:
    /// `zend_emit_assign_znode`). A list target is
    /// [`Self::compile_list_assign`]'s.
    fn compile_assign_to(&mut self, target: &Expr, value: AssignSrc<'_>, line: u32) -> R<Znode> {
        // (`zend_compile_expr` of the `ZEND_AST_ASSIGN` node, which
        // `zend_emit_assign_znode` makes too: the line is its first child's,
        // the target's.)
        self.line = target.span.line;
        // `$GLOBALS[name] = ...`, assigned as a variable is
        // (`is_global_var_fetch` makes it `ZEND_AST_VAR`), and an auto
        // global: the variable fetched for writing by name (delayed), the
        // value, then `ZEND_ASSIGN` to the fetch's `VAR` on the variable's
        // line.
        if is_global_var_fetch(target) || is_var_by_name(target) {
            let mut delayed = Vec::new();
            let var = self.delayed_compile_var_w(target, &mut delayed, FETCH_W)?;
            let expr = match value {
                AssignSrc::Node(n) => n,
                AssignSrc::Expr(value) => self.compile_expr(value)?,
            };
            self.emit_delayed_w(delayed);
            self.line = target.span.line;
            return Ok(self.emit_op(op::ASSIGN, var, expr, true).1);
        }
        match &target.kind {
            ExprKind::StaticProp { class, name, .. } => {
                // `zend_compile_assign` of a static property: the delayed
                // fetch (class, name), the value, `ZEND_ASSIGN_STATIC_PROP`
                // and its `OP_DATA`.
                let at = self.compile_static_prop_delayed(class, name)?;
                let r = self.get_temporary_variable();
                let expr = match value {
                    AssignSrc::Node(n) => n,
                    AssignSrc::Expr(value) => self.compile_expr(value)?,
                };
                let o = self.emit_delayed_static_prop(at, op::ASSIGN_STATIC_PROP);
                (self.ops[o].result_type, self.ops[o].result) = (IS_TMP_VAR, r);
                self.emit_op(op::OP_DATA, expr, Znode::Unused, false);
                Ok(Znode::Tmp(r))
            }
            ExprKind::Dim { base, index } => {
                self.compile_assign_dim(base, index.as_deref(), value, line)
            }
            ExprKind::Prop {
                object,
                name: php_parser::ast::MemberName::Ident(id),
                nullsafe: false,
            } => self.compile_assign_obj(object, &id.name, value, id.span.line),
            // `$v->$name = ...` / `$this->{expr} = ...` (a plain container):
            // the name compiled before the value; a constant one the
            // literal with its cache slots.
            ExprKind::Prop {
                object,
                name: php_parser::ast::MemberName::Expr(name),
                nullsafe: false,
            } if matches!(&object.kind, ExprKind::Var(VarName::Name(n)) if is_simple_cv(&n.name) || (&*n.name == b"this" && self.this_ok)) =>
            {
                let ExprKind::Var(VarName::Name(n)) = &object.kind else {
                    return Err(unsup());
                };
                let var = if &*n.name == b"this" {
                    Znode::Unused
                } else {
                    Znode::Cv(self.lookup_cv(&n.name))
                };
                let key = match self.compile_expr(name)? {
                    Znode::Const(v) => {
                        Znode::Const(Value::Str(self.ct_to_zstr(&v).ok_or_else(|| unsup())?))
                    }
                    k => k,
                };
                // `zend_delayed_emit_op` pushes right after the name
                // compiles, stamping the push-time (name's) line; the
                // value compiled after the push does not change it.
                let name_line = self.line;
                let r = self.get_temporary_variable();
                let expr = match value {
                    AssignSrc::Node(n) => n,
                    AssignSrc::Expr(value) => self.compile_expr(value)?,
                };
                // The op keeps the line the name compile left.
                self.line = name_line;
                let slots = matches!(key, Znode::Const(_));
                let (at, _) = self.emit_op(op::ASSIGN_OBJ, var, key, false);
                (self.ops[at].result_type, self.ops[at].result) = (IS_TMP_VAR, r);
                if slots {
                    let slot = self.alloc_kept_slots(3);
                    self.ops[at].extended_value = slot;
                }
                self.emit_op(op::OP_DATA, expr, Znode::Unused, false);
                Ok(Znode::Tmp(r))
            }
            // `<container>->{expr} = ...` (`$a[$k]->{$name} = ...`): the
            // container fetched for writing (delayed, a `ZEND_FETCH_DIM_W`
            // marked `ZEND_FETCH_DIM_OBJ`), the name, the value, then the
            // fetches and `ZEND_ASSIGN_OBJ` (a literal name with its three
            // cache slots) and its `OP_DATA`.
            ExprKind::Prop {
                object,
                name: php_parser::ast::MemberName::Expr(name),
                nullsafe: false,
            } => {
                let mut delayed = Vec::new();
                let var = self.delayed_prop_container(object, &mut delayed, FETCH_W)?;
                let key = match self.compile_expr(name)? {
                    Znode::Const(v) => {
                        Znode::Const(Value::Str(self.ct_to_zstr(&v).ok_or_else(|| unsup())?))
                    }
                    k => k,
                };
                // `zend_delayed_emit_op` pushes right after the name
                // compiles, stamping the push-time (name's) line; the
                // value compiled after the push does not change it.
                let name_line = self.line;
                let r = self.get_temporary_variable();
                let expr = match value {
                    AssignSrc::Node(n) => n,
                    AssignSrc::Expr(value) => self.compile_expr(value)?,
                };
                self.emit_delayed_w(delayed);
                self.line = name_line;
                let slots = matches!(key, Znode::Const(_));
                let (at, _) = self.emit_op(op::ASSIGN_OBJ, var, key, false);
                (self.ops[at].result_type, self.ops[at].result) = (IS_TMP_VAR, r);
                if slots {
                    let slot = self.alloc_kept_slots(3);
                    self.ops[at].extended_value = slot;
                }
                self.emit_op(op::OP_DATA, expr, Znode::Unused, false);
                Ok(Znode::Tmp(r))
            }
            ExprKind::Var(VarName::Name(n)) if is_simple_cv(&n.name) => {
                // `zend_compile_assign` of a simple variable: `ZEND_ASSIGN`
                // on the variable's line.
                let var = Znode::Cv(self.lookup_cv_w(&n.name));
                let expr = match value {
                    AssignSrc::Node(n) => n,
                    AssignSrc::Expr(value) => self.compile_expr(value)?,
                };
                self.line = target.span.line;
                Ok(self.emit_op(op::ASSIGN, var, expr, true).1)
            }
            _ => Err(unsup_what(&format!("assign_{:?}", target.kind))),
        }
    }

    /// `zend_compile_assign` of a `list()`/`[...]` target: the value
    /// compiled (a plain variable copied to a temporary first, so
    /// `[$a, $b] = $a` reads it before any element is assigned; with no
    /// result, `[$a, $b] = [$b, $a]` assigns the values directly,
    /// `zend_try_compile_list_assign_from_array`), then
    /// [`Self::compile_list_assign`]. The expression's value is the right
    /// side; a statement's is none. By-reference elements
    /// (`ZEND_FETCH_LIST_W`, `ZEND_MAKE_REF`) are not ported yet.
    fn compile_list_assign_expr(
        &mut self,
        items: &[Option<php_parser::ast::ArrayItem>],
        syntax: php_parser::ast::ArraySyntax,
        value: &Expr,
        stmt: bool,
    ) -> R<Option<Znode>> {
        let refs = list_has_refs(items);
        if !refs && stmt && self.try_compile_list_assign_from_array(items, syntax, value)? {
            return Ok(None);
        }
        // `zend_compile_list_assign` never moves the cursor: the elements'
        // fetches stamp it as they compile (a keyed element compiles its key
        // first, a nested list recurses without a reset), so the cursor when
        // the RHS starts compiling is the list's recursively-first element's
        // line — and the first unkeyed element's `FETCH_LIST_R` goes on it.
        if let Some(l) = list_start_line(items) {
            self.line = l;
        }
        let expr = match &value.kind {
            // A list taking references: the value compiled for writing by
            // reference (`zend_compile_var(BP_VAR_W, by_ref = 1)`; a value
            // that is no variable is a compile error), then made a
            // reference (`ZEND_MAKE_REF`: the variable may be part of the
            // array).
            _ if refs => {
                let n = match &value.kind {
                    ExprKind::Call { .. }
                    | ExprKind::MethodCall {
                        nullsafe: false, ..
                    }
                    | ExprKind::StaticCall { .. } => {
                        self.func_arg = true;
                        let n = self.compile_expr(value);
                        self.func_arg = false;
                        n?
                    }
                    ExprKind::Prop { nullsafe: true, .. } => {
                        return Err(cerr(
                            "Cannot take reference of a nullsafe chain",
                            value.span.line,
                        ));
                    }
                    _ => self.compile_send_ref_var(value)?.ok_or_else(|| unsup())?,
                };
                // `zend_compile_list_assign`: no cursor move — `MAKE_REF`
                // keeps the line the value's compile left.
                let (at, _) = self.emit_op(op::MAKE_REF, n, Znode::Unused, false);
                let r = self.get_temporary_variable();
                (self.ops[at].result_type, self.ops[at].result) = (crate::zend_op::IS_VAR, r);
                Znode::Var(r)
            }
            ExprKind::Var(VarName::Name(n)) if is_simple_cv(&n.name) => {
                let cv = Znode::Cv(self.lookup_cv_w(&n.name));
                // `zend_compile_list_assign`: no cursor move — the `QM_ASSIGN`
                // keeps the line the target compiles left (the cursor is set
                // to the list's recursively-first-element line before the
                // RHS compiles).
                self.emit_op(op::QM_ASSIGN, cv, Znode::Unused, true).1
            }
            ExprKind::Var(_) => return Err(unsup()),
            _ => self.compile_expr(value)?,
        };
        if stmt {
            self.compile_list_assign(items, syntax, expr)?;
            Ok(None)
        } else {
            let keep = expr.clone();
            self.compile_list_assign_keep(items, syntax, &keep)?;
            Ok(Some(keep))
        }
    }

    /// `zend_try_compile_list_assign_from_array`: a flat, unkeyed list
    /// assigned an array literal of as many plain values. The values are
    /// compiled in order (a variable copied to a temporary), then each
    /// target takes its own.
    fn try_compile_list_assign_from_array(
        &mut self,
        items: &[Option<php_parser::ast::ArrayItem>],
        syntax: php_parser::ast::ArraySyntax,
        value: &Expr,
    ) -> R<bool> {
        let ExprKind::Array { items: values, .. } = &value.kind else {
            return Ok(false);
        };
        // `zend_list_assign_from_array_applies`.
        if items.is_empty() || values.len() != items.len() {
            return Ok(false);
        }
        let plain = |i: &Option<php_parser::ast::ArrayItem>| {
            i.as_ref()
                .is_some_and(|i| i.key.is_none() && !i.by_ref && !i.unpack)
        };
        if !items.iter().all(|t| {
            plain(t)
                && !matches!(
                    t.as_ref().map(|t| &t.value.kind),
                    Some(ExprKind::Array { .. })
                )
        }) || !values.iter().all(plain)
        {
            return Ok(false);
        }
        verify_list_targets(items, syntax)?;
        let mut nodes = Vec::with_capacity(values.len());
        for v in values.iter().flatten() {
            let mut n = self.compile_expr(&v.value)?;
            if matches!(n, Znode::Cv(_)) {
                n = self.emit_op(op::QM_ASSIGN, n, Znode::Unused, true).1;
            }
            nodes.push(n);
        }
        for (t, n) in items.iter().flatten().zip(nodes) {
            let r = self.compile_assign_to(&t.value, AssignSrc::Node(n), t.value.span.line)?;
            self.do_free(&r)?;
        }
        Ok(true)
    }

    /// [`Self::compile_list_assign`] whose container stays (the
    /// expression's result): no `zend_do_free` of it.
    fn compile_list_assign_keep(
        &mut self,
        items: &[Option<php_parser::ast::ArrayItem>],
        syntax: php_parser::ast::ArraySyntax,
        expr: &Znode,
    ) -> R<()> {
        verify_list_targets(items, syntax)?;
        let keyed = items.iter().flatten().any(|i| i.key.is_some());
        for (i, elem) in items.iter().enumerate() {
            let Some(elem) = elem else { continue };
            // `zend_propagate_list_refs`: an element taken by reference, or
            // a nested list taking one.
            let by_ref = elem.by_ref
                || matches!(&elem.value.kind, ExprKind::Array { items, .. } if list_has_refs(items));
            let dim = match &elem.key {
                Some(k) => numeric_dim(self.compile_expr(k)?),
                None if keyed => return Err(unsup()),
                #[allow(clippy::cast_possible_wrap)]
                None => (Znode::Const(Value::Int(i as i64)), None),
            };
            // By reference: fetched for writing (`ZEND_FETCH_DIM_W` from a
            // compiled variable, else `ZEND_FETCH_LIST_W`), into a `VAR`
            // made a reference (`ZEND_MAKE_REF`).
            let opcode = match (by_ref, expr) {
                (false, _) => op::FETCH_LIST_R,
                (true, Znode::Cv(_)) => op::FETCH_DIM_W,
                (true, _) => op::FETCH_LIST_W,
            };
            let (at, fetched) = self.emit_op(opcode, expr.clone(), dim.0, !by_ref);
            self.numeric_dim_original(at, dim.1);
            let fetched = if by_ref {
                let r = self.get_temporary_variable();
                (self.ops[at].result_type, self.ops[at].result) = (crate::zend_op::IS_VAR, r);
                let (at, _) = self.emit_op(op::MAKE_REF, Znode::Var(r), Znode::Unused, false);
                let r = self.get_temporary_variable();
                (self.ops[at].result_type, self.ops[at].result) = (crate::zend_op::IS_VAR, r);
                Znode::Var(r)
            } else {
                fetched
            };
            if let ExprKind::Array {
                items: inner,
                syntax: s,
            } = &elem.value.kind
            {
                self.compile_list_assign(inner, *s, fetched)?;
            } else if elem.by_ref {
                // `zend_emit_assign_ref_znode`.
                let r = self.compile_assign_ref(
                    &elem.value,
                    RefSrc::Node(fetched),
                    elem.value.span.line,
                )?;
                self.do_free(&r)?;
            } else {
                let r = self.compile_assign_to(
                    &elem.value,
                    AssignSrc::Node(fetched),
                    elem.value.span.line,
                )?;
                self.do_free(&r)?;
            }
        }
        Ok(())
    }

    /// `zend_compile_list_assign` with no result: each element's
    /// `ZEND_FETCH_LIST_R` (its index, or its key) assigned to its target
    /// (a nested list in turn), then the container freed.
    fn compile_list_assign(
        &mut self,
        items: &[Option<php_parser::ast::ArrayItem>],
        syntax: php_parser::ast::ArraySyntax,
        expr: Znode,
    ) -> R<()> {
        self.compile_list_assign_keep(items, syntax, &expr)?;
        self.do_free(&expr)
    }

    /// `zend_compile_func_decl` of a closure's own op array: its
    /// parameters, `ZEND_GENERATOR_CREATE`, then its bound variables'
    /// `ZEND_BIND_STATIC`s (`zend_compile_closure_uses`,
    /// `ZEND_BIND_EXPLICIT`, or an arrow function's
    /// `zend_compile_implicit_closure_uses`, `ZEND_BIND_IMPLICIT`), each in
    /// `static_variables` before the body's own statics; then the body (an
    /// arrow function's expression returned). The enclosing class is the
    /// closure's, its scope not known at compile time.
    #[allow(clippy::cast_possible_truncation)]
    fn compile_closure_body(
        &self,
        uses: &[(Vec<u8>, bool, bool)],
        name: &ZStr,
        ast: LambdaAst<'_>,
    ) -> R<ZendCompile> {
        // `ZEND_BIND_REF`, `ZEND_BIND_IMPLICIT`, `ZEND_BIND_EXPLICIT`.
        const BIND_REF: u32 = 1;
        const BIND_IMPLICIT: u32 = 2;
        const BIND_EXPLICIT: u32 = 4;
        let (
            attributes,
            is_static,
            by_ref,
            params,
            return_type,
            is_generator,
            end_line,
            start_line,
        ) = match ast {
            LambdaAst::Closure(c) => (
                &c.attributes,
                c.is_static,
                c.by_ref,
                &c.params,
                &c.return_type,
                c.is_generator,
                c.end_line,
                c.span.line,
            ),
            LambdaAst::Arrow(a) => (
                &a.attributes,
                a.is_static,
                a.by_ref,
                &a.params,
                &a.return_type,
                a.is_generator,
                a.body.span.line,
                a.span.line,
            ),
        };
        // (As a function's: a call's deprecation or no-discard notice is
        // not made yet, and a by-reference generator yields by value.)
        let _ = attributes;
        let return_type = match return_type {
            Some(_) if is_generator => None,
            Some(t) => Some(ret_type_of(t).ok_or_else(|| unsup())?),
            None => None,
        };
        let mut f = ZendCompile {
            ns: self.ns.clone(),
            strict_types: self.strict_types,
            ticks: self.ticks,
            assertions: self.assertions,
            halt_offset: self.halt_offset,
            return_type,
            // `{closure:...}` (`zend_begin_func_decl`), as the declaration
            // names it.
            function_name: name.clone(),
            declared: self.declared.clone(),
            internal: self.internal.clone(),
            no_builtins: self.no_builtins,
            precision: self.precision,
            user_fns: self.user_fns.clone(),
            ct_constants: self.ct_constants.clone(),
            filename: self.filename.clone(),
            class_decl: self.class_decl.clone(),
            declared_class: self.declared_class.clone(),
            class_const: self.class_const.clone(),
            method_on_zend: self.method_on_zend.clone(),
            closure_decl: self.closure_decl.clone(),
            func_decl: self.func_decl.clone(),
            anon_class: self.anon_class.clone(),
            // The anonymous-class counter: the body takes its numbers
            // from here (the caller writes the final value back).
            anon_base: self.anon_base,
            anon_next: self.anon_next,
            fn_idx_base: self.fn_idx_base + self.record.functions.len(),
            class_idx_base: self.class_idx_base + self.record.classes.len(),
            // `this_guaranteed_exists`: a closure that is not static has the
            // `$this` of the code around it, walking out through enclosing
            // closures to a method (`$this` when not static) or to a
            // function or script (none: `ZEND_FETCH_THIS`, which throws).
            this_ok: !is_static && self.this_ok,
            in_closure: true,
            in_trait: self.in_trait,
            class_lc: self.class_lc.clone(),
            class_name: self.class_name.clone(),
            ..ZendCompile::default()
        };
        f.is_generator = is_generator;
        f.returns_ref = by_ref;
        // `CG(zend_lineno) = decl->start_lineno`: the parameters' ops and
        // `ZEND_GENERATOR_CREATE` are on the declaration's first line.
        f.line = start_line;
        f.compile_params(params)?;
        if is_generator {
            f.emit_op(op::GENERATOR_CREATE, Znode::Unused, Znode::Unused, false);
        }
        for (name, by_ref, implicit) in uses {
            if !is_simple_cv(name) {
                return Err(unsup());
            }
            let offset = (f.static_variables.len() * crate::zend_execute::ZEND_BUCKET_SIZE) as u32;
            f.static_variables.push(Value::Null);
            let cv = f.lookup_cv(name);
            let (at, _) = f.emit_op(op::BIND_STATIC, Znode::Cv(cv), Znode::Unused, false);
            let mode = if *implicit {
                BIND_IMPLICIT
            } else {
                BIND_EXPLICIT
            };
            f.ops[at].extended_value = offset | mode | if *by_ref { BIND_REF } else { 0 };
        }
        match ast {
            LambdaAst::Closure(c) => {
                for s in &c.body {
                    f.compile_stmt(s)?;
                }
                f.line = end_line;
            }
            LambdaAst::Arrow(a) => {
                // A `never` function's expression is not returned.
                if f.return_type.as_ref().is_some_and(|r| r.never) {
                    let n = f.compile_expr(&a.body)?;
                    f.do_free(&n)?;
                } else {
                    let ret = php_parser::ast::Stmt {
                        kind: StmtKind::Return(Some((*a.body).clone())),
                        span: a.body.span,
                    };
                    f.compile_stmt(&ret)?;
                }
                f.line = end_line;
            }
        }
        f.emit_final_return(false);
        f.resolve_brk_cont()?;
        f.dce_unused_statics();
        Ok(f)
    }

    /// Synthesizes a closure's `{closure:...}` host name matching
    /// `compiler/decl.rs::closure_name`, used when running standalone without
    /// a pre-built `closure_decl` lookup.
    fn closure_name(&self, line: u32) -> ZStr {
        if let Some(n) = &self.closure_name_override {
            return n.clone();
        }
        if let Some(owner) = &self.attr_owner {
            return ZStr::from_message(&format!("{{closure:{owner}:{line}}}"));
        }
        let fn_name = if self.const_expr {
            self.function_const.as_ref().unwrap_or(&self.function_name)
        } else {
            &self.function_name
        };
        let (scope, name, call): (&[u8], &[u8], bool) = if self.in_closure {
            (b"", fn_name.as_bytes(), false)
        } else if !self.is_main && !fn_name.is_empty() {
            match &self.class_name {
                Some(c) => (c.as_bytes(), fn_name.as_bytes(), true),
                None => (b"", fn_name.as_bytes(), true),
            }
        } else {
            (
                b"",
                self.filename
                    .as_ref()
                    .map_or(b"".as_slice(), ZStr::as_bytes),
                false,
            )
        };
        let line = line.to_string();
        let mut s = Vec::with_capacity(16 + scope.len() + name.len() + line.len());
        s.extend_from_slice(b"{closure:");
        if !scope.is_empty() {
            s.extend_from_slice(scope);
            s.extend_from_slice(b"::");
        }
        s.extend_from_slice(name);
        if call {
            s.extend_from_slice(b"()");
        }
        s.push(b':');
        s.extend_from_slice(line.as_bytes());
        s.push(b'}');
        ZStr::from(s)
    }

    /// `zend_compile_func_decl` of a closure (`FUNC_DECL_LEVEL_NESTED`):
    /// `ZEND_DECLARE_LAMBDA_FUNCTION` (the declaration's index; a cache slot
    /// pair for a static closure with no bound or static variables in a
    /// function, `zend_compile_func_decl_ex`), then `ZEND_BIND_LEXICAL` per
    /// bound variable (`zend_compile_closure_binding`: the use's position,
    /// `ZEND_BIND_REF`/`ZEND_BIND_IMPLICIT`). The body is the old unit's.
    fn compile_lambda(
        &mut self,
        decl_start: u32,
        cacheable: bool,
        explicit: Option<&[(&[u8], bool)]>,
        line: u32,
        ast: LambdaAst<'_>,
    ) -> R<Znode> {
        // When `ZEND_JMP_FRAMELESS` compiles a call's arguments twice (fallback
        // + frameless branch), a lambda inside the arguments was already
        // compiled and recorded on the first branch: reuse its index and uses
        // instead of emitting a duplicate `FnRecord` for the same AST node.
        if self.closure_decl.is_none() {
            if let Some(&(_, existing_local)) = self
                .record
                .closure_starts
                .iter()
                .find(|&&(s, _)| s == decl_start)
            {
                let rec = &self.record.functions[existing_local];
                let idx = rec.idx.unwrap_or(
                    u32::try_from(self.fn_idx_base + existing_local).map_err(|_| unsup())?,
                );
                let uses = rec.uses.clone().unwrap_or_default();
                return Ok(self.emit_lambda_decl(idx, cacheable, &uses, line, ast));
            }
        }
        let (preset_idx, uses, name) = match self.closure_decl.as_ref() {
            Some(f) => {
                let (idx, uses, name) = (f.0)(decl_start).ok_or_else(|| unsup())?;
                (Some(idx), uses, name)
            }
            None => {
                let uses = match ast {
                    LambdaAst::Closure(_) => explicit
                        .unwrap_or(&[])
                        .iter()
                        .map(|&(n, r)| (n.to_vec(), r, false))
                        .collect(),
                    LambdaAst::Arrow(a) => collect_arrow_uses(a),
                };
                let name = self.closure_name(line);
                (None, uses, name)
            }
        };
        if let Some(ex) = explicit {
            if ex.len() != uses.len()
                || ex
                    .iter()
                    .zip(&uses)
                    .any(|((n, r), (un, ur, _))| *n != un.as_slice() || r != ur)
            {
                return Err(unsup());
            }
        }
        if uses.iter().any(|(n, _, _)| !is_simple_cv(n)) {
            return Err(unsup());
        }
        // The body on C's ops where it compiles (else the old unit's), under
        // its declaration's index. The body's own nested declarations (a
        // function, class, closure or anonymous class declared inside it)
        // merge into the enclosing record first, as the old compiler's
        // nesting does: `compile_closure` compiles the body before
        // `add_function`/`note_closure_start`, so a nested declaration
        // lands before the closure that encloses it. A body that does not
        // compile on C's ops keeps the old unit's — the declaration is
        // still recorded (the op is emitted from the lookup either way,
        // and the old compiler's record has it too). In standalone mode
        // (`preset_idx.is_none()`), there is no old unit to fall back to, so
        // body failure fails the pass.
        let body_opt = match self.compile_closure_body(&uses, &name, ast) {
            Ok(mut body) => {
                self.record.merge_child(std::mem::take(&mut body.record));
                // The anonymous-class numbers the body consumed continue with
                // the next declaration of this pass.
                self.anon_next = body.anon_next;
                Some(body)
            }
            Err(e) if preset_idx.is_none() => return Err(e),
            Err(_) => None,
        };
        // The closure's own record: its name as the unit table carries it
        // (`{closure:...}`), its uses as `(name, by_ref, implicit)` in binding
        // order, and `closure_starts`' `(decl_start, index)`.
        let closure_idx = self.record.functions.len();
        let idx = match preset_idx {
            Some(i) => i,
            None => u32::try_from(self.fn_idx_base + closure_idx).map_err(|_| unsup())?,
        };
        if let Some(body) = body_opt {
            self.functions.push((closure_key(idx), body));
        }
        self.record.functions.push(FnRecord {
            lc: name.as_bytes().to_vec(),
            // A closure's host name is synthesized from its scope and
            // declaration site (the old `closure_name()`); the record's
            // `lc` carries that synthesized name verbatim, so `name` is
            // empty and the builder takes the host name from `lc`.
            name: Vec::new(),
            line,
            idx: Some(idx),
            uses: Some(uses.clone()),
            start: decl_start,
            nested: true,
        });
        self.record.closure_starts.push((decl_start, closure_idx));
        Ok(self.emit_lambda_decl(idx, cacheable, &uses, line, ast))
    }

    /// `zend_begin_func_decl`'s `ZEND_DECLARE_LAMBDA_FUNCTION` for the
    /// declaration `idx` (its `extended_value` a cache slot pair for a
    /// static closure with no bound or static variables in a function,
    /// else `u32::MAX`: not cached), then `zend_compile_closure_binding` /
    /// `compile_implicit_lexical_binds`: a `ZEND_BIND_LEXICAL` per bound
    /// variable (its position, `ZEND_BIND_REF`, `ZEND_BIND_IMPLICIT`), the
    /// variable looked up with plain `lookup_cv` (no `$http_response_header`
    /// deprecation, and a by-reference use is not an assignment to it). Both
    /// compiles of a closure in the arguments of a `ZEND_JMP_FRAMELESS` call
    /// come here, so the two branches create and bind it alike.
    fn emit_lambda_decl(
        &mut self,
        idx: u32,
        cacheable: bool,
        uses: &[(Vec<u8>, bool, bool)],
        line: u32,
        ast: LambdaAst<'_>,
    ) -> Znode {
        self.line = line;
        let (at, closure) = self.emit_op(
            op::DECLARE_LAMBDA_FUNCTION,
            Znode::Unused,
            Znode::Unused,
            true,
        );
        self.ops[at].op2 = idx;
        self.ops[at].extended_value =
            if cacheable && uses.is_empty() && !self.is_main && !self.function_name.is_empty() {
                let slot = self.alloc_cache_slot();
                self.alloc_cache_slot();
                slot
            } else {
                u32::MAX
            };
        for (i, (name, by_ref, implicit)) in uses.iter().enumerate() {
            // `zend_compile_closure_binding`: `CG(zend_lineno) =
            // zend_ast_get_lineno(var_name_ast)` (an arrow function's
            // implicit ones stay on the declaration's line).
            self.line = lambda_use_line(ast, i).unwrap_or(self.line);
            let cv = Znode::Cv(self.lookup_cv(name));
            let (bat, _) = self.emit_op(op::BIND_LEXICAL, closure.clone(), cv, false);
            #[allow(clippy::cast_possible_truncation)]
            {
                self.ops[bat].extended_value =
                    ((i as u32) << 3) | u32::from(*by_ref) | (u32::from(*implicit) << 1);
            }
        }
        // `zend_compile_func_decl` leaves `CG(zend_lineno)` on the
        // declaration's last line ("put the implicit return on the really
        // last line"): the ops after the closure are stamped with it.
        self.line = lambda_end_line(ast);
        closure
    }

    /// `zend_compile_dim`/`zend_compile_prop` for reading (`opcode`
    /// `FETCH_DIM_R` for `BP_VAR_R`, `FETCH_DIM_IS` for `BP_VAR_IS`).
    fn compile_dim(&mut self, e: &Expr, opcode: u8) -> R<Znode> {
        self.compile_fetch_chain(e, opcode == op::FETCH_DIM_IS, None)
            .map(|(n, _)| n)
    }

    /// A chain of `[dim]` and `->prop` fetches for reading, as
    /// `zend_delayed_compile_var` delays them: the base compiled, then each
    /// segment's offset or name inner to outer (each fetch's temporary
    /// numbered then), and the fetches emitted after all of them in that
    /// order (`FETCH_DIM_R`/`FETCH_OBJ_R`, or the `_IS` ones). `isset`:
    /// the outermost becomes `ZEND_ISSET_ISEMPTY_DIM_OBJ`/`_PROP_OBJ`
    /// (`ZEND_ISEMPTY` for `Some(true)`). Also the outermost op's index.
    /// The base is a compiled variable or an expression's value (`$this`,
    /// `?->` and the others are not ported yet).
    #[allow(clippy::cast_possible_truncation)]
    fn compile_fetch_chain(
        &mut self,
        e: &Expr,
        is: bool,
        isset: Option<bool>,
    ) -> R<(Znode, usize)> {
        enum Seg<'a> {
            Dim(&'a Expr),
            Prop(&'a php_parser::ast::Ident),
            PropExpr(&'a Expr),
        }
        let mut chain = Vec::new();
        let mut cur = e;
        loop {
            match &cur.kind {
                ExprKind::Dim { base, index } => {
                    let Some(idx) = index.as_deref() else {
                        return Err(cerr("Cannot use [] for reading", cur.span.line));
                    };
                    chain.push((Seg::Dim(idx), cur.span.line, false));
                    cur = base;
                }
                ExprKind::Prop {
                    object,
                    name: php_parser::ast::MemberName::Ident(id),
                    nullsafe,
                } => {
                    chain.push((Seg::Prop(id), cur.span.line, *nullsafe));
                    cur = object;
                }
                ExprKind::Prop {
                    object,
                    name: php_parser::ast::MemberName::Expr(name),
                    nullsafe,
                } => {
                    chain.push((Seg::PropExpr(name), cur.span.line, *nullsafe));
                    cur = object;
                }
                _ => break,
            }
        }
        let first_is_prop = matches!(chain.last(), Some((Seg::Prop(_) | Seg::PropExpr(_), _, _)));
        if let Some(lim) = self.stack_limit {
            if lim.used.saturating_add(
                chain
                    .len()
                    .saturating_mul(crate::compiler::stack::VAR_FRAME_BYTES),
            ) > lim.size
            {
                return Err(unsup());
            }
        }
        // `$this?->p`: no `ZEND_JMP_NULL` (it throws when there is no
        // `$this`).
        let base_is_this =
            matches!(&cur.kind, ExprKind::Var(VarName::Name(n)) if &*n.name == b"this");
        // The `ZEND_JMP_NULL`s this chain emits, committed here for
        // `isset()`/`empty()` (`zend_compile_expr` of their node in C).
        let checkpoint = self.sc_jumps.len();
        let mut static_base = None;
        let mut node = match &cur.kind {
            ExprKind::Var(VarName::Name(n)) if is_simple_cv(&n.name) && &*n.name != b"this" => {
                Znode::Cv(if is {
                    self.lookup_cv(&n.name)
                } else {
                    self.lookup_cv_r(&n.name, cur.span.line)
                })
            }
            // `$this->...` where `$this` exists (`this_guaranteed_exists`):
            // an unused `op1`.
            ExprKind::Var(VarName::Name(n))
                if &*n.name == b"this" && self.this_ok && first_is_prop =>
            {
                Znode::Unused
            }
            // `$this[...]`, and `$this->...` where `$this` is not
            // guaranteed (`zend_delayed_compile_prop`): `ZEND_FETCH_THIS`.
            ExprKind::Var(VarName::Name(n)) if &*n.name == b"this" => self.compile_expr(cur)?,
            // `A::$p[...]`: `zend_compile_static_prop` delayed, its result
            // numbered now, its op the first emitted.
            ExprKind::StaticProp { class, name, .. } => {
                let d = self.compile_static_prop_delayed(class, name)?;
                let r = self.get_temporary_variable();
                static_base = Some((d, r));
                Znode::Tmp(r)
            }
            // An auto global, `ZEND_FETCH_R`/`ZEND_FETCH_IS` global.
            ExprKind::Var(VarName::Name(n)) if is_auto_global(&n.name) => self
                .compile_global_fetch(
                    Znode::Const(Value::Str(ZStr::from(&n.name[..]))),
                    is,
                    cur.span.line,
                ),
            // `$$name[...]`: fetched by name in the frame's symbol table.
            ExprKind::Var(VarName::Expr(name)) => {
                let (n, ext) = self.compile_var_name(name)?;
                self.compile_var_fetch(n, ext, is, cur.span.line)
            }
            // `$GLOBALS[name]...` (`is_globals_fetch`): the global variable
            // fetched by name, the rest of the chain from it.
            // (`isset`/`empty` of `$GLOBALS[name]` itself is
            // `ZEND_ISSET_ISEMPTY_VAR`: not ported yet.)
            ExprKind::Var(VarName::Name(n))
                if &*n.name == b"GLOBALS"
                    && matches!(chain.last(), Some((Seg::Dim(_), _, _)))
                    && (chain.len() > 1 || isset.is_none()) =>
            {
                let Some((Seg::Dim(index), line, _)) = chain.pop() else {
                    return Err(unsup());
                };
                let name = self.compile_expr(index)?;
                self.compile_global_fetch(name, is, line)
            }
            ExprKind::Var(VarName::Name(n)) => {
                return Err(unsup_what(&format!(
                    "base_{}",
                    php_runtime::message::text(&n.name)
                )))
            }
            // Not a variable: the value of the expression (a call an inner
            // part of this chain, `zend_short_circuiting_mark_inner`).
            _ => {
                self.sc_inner = is_short_circuited_kind(cur);
                // `zend_compile_var_inner` under memoization (`??=`'s
                // target): a call or a pipe is memoized for `BP_VAR_W`.
                self.memoize_w = self.memoize_mode != 0
                    && matches!(
                        &cur.kind,
                        ExprKind::Call { .. }
                            | ExprKind::MethodCall { .. }
                            | ExprKind::StaticCall { .. }
                            | ExprKind::Pipe { .. }
                    );
                // `zend_mark_const_object_fetch`: a constant that is the
                // object of a property fetch (through any `[dim]`s) is
                // compiled by `zend_delayed_compile_var` itself, so not
                // memoized either.
                let const_object = self.memoize_mode != 0
                    && matches!(cur.kind, ExprKind::Const(_) | ExprKind::ClassConst { .. })
                    && chain
                        .iter()
                        .rev()
                        .find(|(seg, _, _)| !matches!(seg, Seg::Dim(_)))
                        .is_some();
                let memo = self.memoize_mode;
                if const_object {
                    self.memoize_mode = 0;
                }
                let n = self.compile_expr(cur);
                self.memoize_mode = memo;
                self.memoize_w = false;
                n?
            }
        };
        let mut delayed = Vec::with_capacity(chain.len());
        let mut first = true;
        for (seg, line, nullsafe) in chain.into_iter().rev() {
            // `$a?->b` (`zend_delayed_compile_prop`): the delayed fetches
            // of its object emitted, then `ZEND_JMP_NULL` of it.
            if nullsafe && !(first && base_is_this) {
                if let Some((d, r)) = static_base.take() {
                    let at = self.emit_delayed_static_prop(
                        d,
                        if is {
                            op::FETCH_STATIC_PROP_IS
                        } else {
                            op::FETCH_STATIC_PROP_R
                        },
                    );
                    (self.ops[at].result_type, self.ops[at].result) = (IS_TMP_VAR, r);
                }
                self.emit_chain_fetches(std::mem::take(&mut delayed), None);
                self.line = line;
                self.emit_jmp_null(node.clone(), is);
            }
            first = false;
            // The segment's own line: `zend_delayed_compile_prop` and
            // `zend_delayed_compile_dim` compile the name/offset first and
            // stamp the delayed fetch with the line that compile left, so
            // each segment warns of its own line, not the chain's.
            let (opcode, key, slots, orig, line) = match seg {
                Seg::Dim(index) => {
                    // `zend_handle_numeric_dim`.
                    let (dim, orig) = numeric_dim(self.compile_expr(index)?);
                    let line = self.line;
                    (
                        if is {
                            op::FETCH_DIM_IS
                        } else {
                            op::FETCH_DIM_R
                        },
                        dim,
                        false,
                        orig,
                        line,
                    )
                }
                Seg::Prop(id) => (
                    if is {
                        op::FETCH_OBJ_IS
                    } else {
                        op::FETCH_OBJ_R
                    },
                    Znode::Const(Value::Str(ZStr::from(&id.name[..]))),
                    true,
                    None,
                    // An identifier name compiles to its own line.
                    id.span.line,
                ),
                // `zend_compile_expr(&prop_node, prop_ast)`: a constant
                // name is converted to a string and gets the cache slots.
                Seg::PropExpr(name) => {
                    let key = match self.compile_expr(name)? {
                        Znode::Const(v) => {
                            let s = if v.as_array().is_some() {
                                self.record.warnings.push((
                                    2,
                                    "Array to string conversion".to_string(),
                                    name.span.line,
                                ));
                                ZStr::from(&b"Array"[..])
                            } else {
                                self.ct_to_zstr(&v).ok_or_else(|| unsup())?
                            };
                            Znode::Const(Value::Str(s))
                        }
                        n => n,
                    };
                    let slots = matches!(key, Znode::Const(_));
                    let line = self.line;
                    (
                        if is {
                            op::FETCH_OBJ_IS
                        } else {
                            op::FETCH_OBJ_R
                        },
                        key,
                        slots,
                        None,
                        line,
                    )
                }
            };
            let r = self.get_temporary_variable();
            delayed.push((opcode, node, key, slots, r, line, orig));
            node = Znode::Tmp(r);
        }
        if let Some((d, r)) = static_base {
            let at = self.emit_delayed_static_prop(
                d,
                if is {
                    op::FETCH_STATIC_PROP_IS
                } else {
                    op::FETCH_STATIC_PROP_R
                },
            );
            (self.ops[at].result_type, self.ops[at].result) = (IS_TMP_VAR, r);
        }
        let last = self.emit_chain_fetches(delayed, isset);
        if let Some(empty) = isset {
            self.short_circuiting_commit(checkpoint, &node, if empty { 2 } else { 1 });
        }
        Ok((node, last))
    }

    /// `zend_delayed_compile_end` of a read chain: its delayed fetches
    /// emitted in order, the last one made `isset()`'s or `empty()`'s op
    /// when `isset` says so (`Some(true)`: `empty()`). The last op's number.
    fn emit_chain_fetches(&mut self, delayed: Vec<ChainFetch>, isset: Option<bool>) -> usize {
        let n = delayed.len();
        let mut last = 0;
        for (i, (mut opcode, var, key, slots, r, line, orig)) in delayed.into_iter().enumerate() {
            self.line = line;
            let is_prop = matches!(opcode, op::FETCH_OBJ_R | op::FETCH_OBJ_IS);
            if i + 1 == n && isset.is_some() {
                opcode = if is_prop {
                    op::ISSET_ISEMPTY_PROP_OBJ
                } else {
                    op::ISSET_ISEMPTY_DIM_OBJ
                };
            }
            let (at, _) = self.emit_op(opcode, var, key, false);
            self.numeric_dim_original(at, orig);
            (self.ops[at].result_type, self.ops[at].result) = (IS_TMP_VAR, r);
            if slots {
                // `zend_alloc_cache_slots(3)`.
                let slot = self.alloc_kept_slots(3);
                self.ops[at].extended_value = slot;
            }
            if i + 1 == n && isset == Some(true) {
                self.ops[at].extended_value |= ZEND_ISEMPTY;
            }
            last = at;
        }
        last
    }

    /// `zend_compile_encaps_list`: the parts in a rope (`ZEND_ROPE_INIT`,
    /// `ZEND_ROPE_ADD`, `ZEND_ROPE_END`), adjacent literals joined in one
    /// reserved op; finalized as `zend_compile_rope_finalize` does (one
    /// part a cast, two a `ZEND_FAST_CONCAT`).
    #[allow(clippy::cast_possible_truncation)]
    fn compile_encaps_list(
        &mut self,
        parts: &[php_parser::ast::InterpPart],
        line: u32,
    ) -> R<Znode> {
        use php_parser::ast::InterpPart;
        let mut j = 0u32;
        let mut rope_init = 0usize;
        let mut reserved = 0usize;
        let mut last_const: Option<ZStr> = None;
        let mut last_op = 0usize;
        for part in parts {
            let elem = match part {
                InterpPart::Literal(b, _) => Znode::Const(Value::Str(ZStr::from(&b[..]))),
                // (`${name}` and `${expr}`, `ZEND_ENCAPS_VAR_DOLLAR_CURLY*`:
                // the variable as written any other way. Their compile-time
                // deprecation is the parser's, raised once the file is
                // compiled, whichever ops run it.)
                InterpPart::Expr {
                    expr:
                        Expr {
                            kind: ExprKind::Var(VarName::Name(n)),
                            ..
                        },
                    syntax:
                        php_parser::ast::InterpSyntax::Simple | php_parser::ast::InterpSyntax::Braced,
                } if self.folded.iter().any(|(f, _)| **f == *n.name) => {
                    let v = self
                        .folded
                        .iter()
                        .find(|(f, _)| **f == *n.name)
                        .map(|(_, v)| v);
                    Znode::Const(Value::Str(ZStr::from(v.map_or(&[][..], |v| &v[..]))))
                }
                InterpPart::Expr { expr, .. } => self.compile_expr(expr)?,
            };
            if let Znode::Const(v) = &elem {
                // `convert_to_string`.
                let s = self.ct_to_zstr(v).ok_or_else(|| unsup())?;
                if s.is_empty() {
                    continue;
                }
                if let Some(c) = &last_const {
                    last_const = Some(ZStr::concat_str(c, &s));
                } else {
                    last_const = Some(s);
                    // A place for its `ZEND_ROPE_ADD`.
                    reserved = self.get_next_op(op::NOP);
                }
                continue;
            }
            if j == 0 {
                rope_init = if last_const.is_some() {
                    reserved
                } else {
                    self.ops.len()
                };
            }
            if let Some(c) = last_const.take() {
                self.rope_add_ex(reserved, j, Znode::Const(Value::Str(c)));
                j += 1;
            }
            last_op = self.get_next_op(op::NOP);
            self.rope_add_ex(last_op, j, elem);
            j += 1;
        }
        if j == 0 {
            // Every part was known (a folded local's): the string itself,
            // as opcache's SCCP leaves it. (Its reserved op stays a NOP.)
            return match last_const.take() {
                Some(c) if !self.folded.is_empty() => Ok(Znode::Const(Value::Str(c))),
                _ => Err(unsup()),
            };
        }
        if let Some(c) = last_const.take() {
            last_op = reserved;
            self.rope_add_ex(reserved, j, Znode::Const(Value::Str(c)));
            j += 1;
        }
        self.line = line;
        Ok(self.rope_finalize(j, rope_init, last_op))
    }

    /// `zend_compile_rope_finalize`: the rope of `j` parts from op
    /// `rope_init` to op `last_op` (one part a cast or its constant, two a
    /// `ZEND_FAST_CONCAT`, more `ZEND_ROPE_END` with the temporaries the
    /// string pointers take).
    #[allow(clippy::cast_possible_truncation)]
    fn rope_finalize(&mut self, j: u32, rope_init: usize, last_op: usize) -> Znode {
        const UNSET: u32 = u32::MAX;
        if j == 1 {
            if self.ops[last_op].op2_type == IS_CONST {
                let v = self.literals[self.ops[last_op].op2 as usize].clone();
                make_nop(&mut self.ops[last_op]);
                return Znode::Const(v);
            }
            let r = self.get_temporary_variable();
            let o = &mut self.ops[last_op];
            o.opcode = op::CAST;
            o.extended_value = u32::from(php_runtime::ty::STRING);
            (o.op1_type, o.op1) = (o.op2_type, o.op2);
            (o.op2_type, o.op2) = (IS_UNUSED, 0);
            (o.result_type, o.result) = (IS_TMP_VAR, r);
            return Znode::Tmp(r);
        }
        if j == 2 {
            let (t1, v1) = (self.ops[rope_init].op2_type, self.ops[rope_init].op2);
            let r = self.get_temporary_variable();
            let o = &mut self.ops[last_op];
            o.opcode = op::FAST_CONCAT;
            o.extended_value = 0;
            (o.op1_type, o.op1) = (t1, v1);
            (o.result_type, o.result) = (IS_TMP_VAR, r);
            make_nop(&mut self.ops[rope_init]);
            return Znode::Tmp(r);
        }
        self.ops[rope_init].extended_value = j;
        let r = self.get_temporary_variable();
        let var = self.get_temporary_variable();
        {
            let o = &mut self.ops[last_op];
            o.opcode = op::ROPE_END;
            (o.result_type, o.result) = (IS_TMP_VAR, r);
            o.op1 = var;
        }
        // The slots the rope's string pointers take.
        let mut i = (j as usize * size_of::<usize>()).div_ceil(size_of::<Value>());
        while i > 1 {
            self.get_temporary_variable();
            i -= 1;
        }
        for o in &mut self.ops[rope_init..last_op] {
            if o.opcode == op::ROPE_ADD && o.result == UNSET {
                o.op1 = var;
                o.result = var;
            } else if o.opcode == op::ROPE_INIT && o.result == UNSET {
                o.result = var;
            }
        }
        Znode::Tmp(r)
    }

    /// The format of a `sprintf()`/`printf()` call `zend_compile_func_sprintf`
    /// takes: a constant string under 256 bytes with only `%s`, `%d` and
    /// `%%`, one positional value per placeholder; `None` otherwise (an
    /// ordinary call).
    fn sprintf_format(&mut self, args: &php_parser::ast::ArgList) -> Option<ZStr> {
        use php_parser::ast::ArgKind;
        if args
            .args
            .iter()
            .any(|a| !matches!(a.kind, php_parser::ast::ArgKind::Positional(_)))
        {
            return None;
        }
        let ArgKind::Positional(f) = &args.args.first()?.kind else {
            return None;
        };
        let fmt = self.eval_const_expr(f)?.as_str()?.clone();
        let b = fmt.as_bytes();
        if b.len() >= 256 {
            return None;
        }
        let mut count = 0usize;
        let mut i = 0;
        while let Some(p) = b[i..].iter().position(|&c| c == b'%') {
            match b.get(i + p + 1) {
                Some(b's' | b'd') => count += 1,
                Some(b'%') => {}
                _ => return None,
            }
            i += p + 2;
        }
        (count + 1 == args.args.len()).then_some(fmt)
    }

    /// `zend_compile_func_sprintf` of a format [`Self::sprintf_format`]
    /// accepted: the values compiled first, then a rope of the literal
    /// parts and the values (`%s` a constant folded at compile time, an
    /// array or a float — whose text depends on `precision` — cast at run
    /// time; `%d` a `ZEND_CAST` to int).
    #[allow(clippy::cast_possible_truncation)]
    fn compile_func_sprintf(&mut self, fmt: &ZStr, args: &php_parser::ast::ArgList) -> R<Znode> {
        use php_parser::ast::ArgKind;
        let b = fmt.as_bytes();
        if b.is_empty() {
            return Ok(Znode::Const(Value::Str(ZStr::empty())));
        }
        let mut elements = Vec::with_capacity(args.args.len().saturating_sub(1));
        for a in &args.args[1..] {
            let ArgKind::Positional(e) = &a.kind else {
                return Err(unsup());
            };
            elements.push(Some(self.compile_expr(e)?));
        }
        let mut j = 0u32;
        let mut rope_init = usize::MAX;
        let mut last_op = usize::MAX;
        let mut add = |c: &mut Self, elem: Znode, j: &mut u32| {
            let at = c.get_next_op(op::NOP);
            if *j == 0 {
                rope_init = at;
            }
            c.rope_add_ex(at, *j, elem);
            *j += 1;
            last_op = at;
        };
        let mut n = 0usize;
        let mut offset = 0usize;
        let mut i = 0usize;
        while let Some(p) = b[i..].iter().position(|&c| c == b'%') {
            let mut p = i + p;
            let q = p + 1;
            if b[q] == b'%' {
                // The first `%` kept in the constant part.
                p += 1;
            }
            if p != offset {
                add(
                    self,
                    Znode::Const(Value::Str(ZStr::from(&b[offset..p]))),
                    &mut j,
                );
            }
            if b[q] != b'%' {
                let e = elements
                    .get_mut(n)
                    .and_then(Option::take)
                    .ok_or_else(|| unsup())?;
                let e = match (b[q], e) {
                    (b's', Znode::Const(v)) if matches!(v.kind(), php_runtime::Kind::Array(_)) => {
                        let (at, r) = self.emit_op(op::CAST, Znode::Const(v), Znode::Unused, true);
                        self.ops[at].extended_value = u32::from(php_runtime::ty::STRING);
                        r
                    }
                    (b's', Znode::Const(v)) => {
                        let folded = self.ct_to_zstr(&v);
                        match folded {
                            Some(s) => Znode::Const(Value::Str(s)),
                            // A float's text where the compile-time
                            // `precision` is not known: the run-time cast
                            // to string.
                            None => {
                                let (at, r) =
                                    self.emit_op(op::CAST, Znode::Const(v), Znode::Unused, true);
                                self.ops[at].extended_value = u32::from(php_runtime::ty::STRING);
                                r
                            }
                        }
                    }
                    (b's', e) => e,
                    (_, e) => {
                        let (at, r) = self.emit_op(op::CAST, e, Znode::Unused, true);
                        self.ops[at].extended_value = u32::from(php_runtime::ty::LONG);
                        r
                    }
                };
                add(self, e, &mut j);
                n += 1;
            }
            i = q + 1;
            offset = i;
        }
        if offset != b.len() {
            add(
                self,
                Znode::Const(Value::Str(ZStr::from(&b[offset..]))),
                &mut j,
            );
        }
        Ok(self.rope_finalize(j, rope_init, last_op))
    }

    /// `zend_compile_rope_add_ex`: op `at` made part `num` of the rope
    /// (its temporary numbered when the rope is finalized).
    fn rope_add_ex(&mut self, at: usize, num: u32, elem: Znode) {
        let (t2, v2) = self.set_node(elem);
        let o = &mut self.ops[at];
        if num == 0 {
            o.opcode = op::ROPE_INIT;
        } else {
            o.opcode = op::ROPE_ADD;
            (o.op1_type, o.op1) = (IS_TMP_VAR, u32::MAX);
        }
        (o.op2_type, o.op2) = (t2, v2);
        (o.result_type, o.result) = (IS_TMP_VAR, u32::MAX);
        o.extended_value = num;
    }

    /// `zend_compile_short_circuiting` (`&&`: `and`, `||`: `or`).
    fn compile_short_circuiting(
        &mut self,
        and: bool,
        left: &Expr,
        right: &Expr,
        line: u32,
    ) -> R<Znode> {
        let l = self.compile_expr(left)?;
        self.short_circuit_rest(and, l, |c| c.compile_expr(right), line)
    }

    /// The `&&` of an already compiled left side and `right`.
    fn compile_and_then(
        &mut self,
        l: Znode,
        right: impl FnOnce(&mut Self) -> R<Znode>,
        line: u32,
    ) -> R<Znode> {
        self.short_circuit_rest(true, l, right, line)
    }

    /// `zend_compile_short_circuiting` past its left side.
    fn short_circuit_rest(
        &mut self,
        and: bool,
        l: Znode,
        right: impl FnOnce(&mut Self) -> R<Znode>,
        line: u32,
    ) -> R<Znode> {
        if let Znode::Const(v) = &l {
            // `zend_is_true` at compile time: a NAN is true (the warning of
            // its coercion is the old compiler's).
            let is_true = |v: &Value| {
                const_is_true(v).or(match v.kind() {
                    php_runtime::Kind::Float(f) if f.is_nan() => Some(true),
                    _ => None,
                })
            };
            let t = is_true(v).ok_or_else(|| unsup())?;
            if (and && !t) || (!and && t) {
                return Ok(Znode::Const(Value::Bool(t)));
            }
            let r = right(self)?;
            if let Znode::Const(v) = &r {
                return is_true(v)
                    .map(|t| Znode::Const(Value::Bool(t)))
                    .ok_or_else(|| unsup());
            }
            return Ok(self.emit_op(op::BOOL, r, Znode::Unused, true).1);
        }
        let opnum = self.ops.len();
        self.line = line;
        let left_tmp = if let Znode::Tmp(t) = l { Some(t) } else { None };
        let (at, _) = self.emit_op(
            if and { op::JMPZ_EX } else { op::JMPNZ_EX },
            l,
            Znode::Unused,
            false,
        );
        // The left side's temporary is the result (`SET_NODE`), else a new
        // one (`zend_make_tmp_result`).
        let t = left_tmp.unwrap_or_else(|| self.get_temporary_variable());
        (self.ops[at].result_type, self.ops[at].result) = (IS_TMP_VAR, t);
        let r = right(self)?;
        let (at, _) = self.emit_op(op::BOOL, r, Znode::Unused, false);
        (self.ops[at].result_type, self.ops[at].result) = (IS_TMP_VAR, t);
        self.update_jump_target_to_next(opnum);
        Ok(Znode::Tmp(t))
    }

    /// `zend_try_compile_special_func_ex`: the functions compiled to their
    /// own ops. `None` where C's returns `FAILURE` (the call is then
    /// compiled as any other); those not ported yet are [`Unsupported`].
    fn try_compile_special_func(
        &mut self,
        lc: &[u8],
        args: &php_parser::ast::ArgList,
    ) -> Option<R<Znode>> {
        use php_parser::ast::ArgKind;
        use php_runtime::ty;
        if lc == b"array_map" {
            return self.compile_func_array_map(args);
        }
        let one = match args.args.as_slice() {
            [a] => match &a.kind {
                ArgKind::Positional(e) => Some(e),
                _ => None,
            },
            _ => None,
        };
        let type_check = |t: u8| u32::from(1u16 << t);
        let mask = match lc {
            b"is_null" => type_check(ty::NULL),
            b"is_bool" => type_check(ty::FALSE) | type_check(ty::TRUE),
            b"is_int" => type_check(ty::LONG),
            b"is_float" => type_check(ty::DOUBLE),
            b"is_string" => type_check(ty::STRING),
            b"is_array" => type_check(ty::ARRAY),
            b"is_object" => type_check(ty::OBJECT),
            b"is_resource" => type_check(ty::RESOURCE),
            b"is_scalar" => {
                type_check(ty::FALSE)
                    | type_check(ty::TRUE)
                    | type_check(ty::DOUBLE)
                    | type_check(ty::LONG)
                    | type_check(ty::STRING)
            }
            b"strlen" => {
                // `zend_compile_func_strlen`: a literal's length folded.
                let e = one?;
                return Some(self.compile_expr(e).map(|n| match n {
                    Znode::Const(v) if v.as_str().is_some() => {
                        let len = v.as_str().map_or(0, |s| s.len());
                        Znode::Const(Value::Int(len as i64))
                    }
                    n => self.emit_op(op::STRLEN, n, Znode::Unused, true).1,
                }));
            }
            b"boolval" | b"intval" | b"floatval" | b"strval" => {
                // `zend_compile_func_cast`.
                let e = one?;
                return Some(self.compile_expr(e).map(|n| {
                    if lc == b"boolval" {
                        return self.emit_op(op::BOOL, n, Znode::Unused, true).1;
                    }
                    let (at, r) = self.emit_op(op::CAST, n, Znode::Unused, true);
                    self.ops[at].extended_value = u32::from(match lc {
                        b"intval" => ty::LONG,
                        b"floatval" => ty::DOUBLE,
                        _ => ty::STRING,
                    });
                    r
                }));
            }
            b"count" | b"sizeof" => {
                // `zend_compile_func_count`.
                let e = one?;
                return Some(self.compile_expr(e).map(|n| {
                    let (at, r) = self.emit_op(op::COUNT, n, Znode::Unused, true);
                    self.ops[at].extended_value = u32::from(lc == b"sizeof");
                    r
                }));
            }
            b"chr" => {
                // `zend_compile_func_chr`: an int literal 0..=255 folded;
                // anything else an ordinary call.
                return match one.map(|e| &e.kind) {
                    Some(ExprKind::Int(i)) if (0..=255).contains(i) => {
                        #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
                        let c = *i as u8;
                        Some(Ok(Znode::Const(Value::Str(ZStr::from_byte(c)))))
                    }
                    _ => None,
                };
            }
            b"ord" => {
                // `zend_compile_func_ord`: a one-byte string literal folded.
                return match one.map(|e| &e.kind) {
                    Some(ExprKind::String(st)) if st.len() == 1 => {
                        Some(Ok(Znode::Const(Value::Int(i64::from(st[0])))))
                    }
                    _ => None,
                };
            }
            b"clone" => {
                // `zend_compile_func_clone`: `ZEND_CLONE` of one argument.
                let e = one?;
                return Some(
                    self.compile_expr(e)
                        .map(|n| self.emit_op(op::CLONE, n, Znode::Unused, true).1),
                );
            }
            b"gettype" => {
                // `zend_compile_func_gettype`: `ZEND_GET_TYPE`.
                let e = one?;
                return Some(
                    self.compile_expr(e)
                        .map(|n| self.emit_op(op::GET_TYPE, n, Znode::Unused, true).1),
                );
            }
            b"array_map" => {
                // `zend_compile_func_array_map`: only two arguments whose
                // callback is a first-class callable (`f(...)`); anything
                // else is an ordinary call.
                let callback_fcc = args.args.len() == 2
                    && matches!(&args.args[0].kind, php_parser::ast::ArgKind::Positional(Expr {
                        kind: ExprKind::Call { args: a, .. } | ExprKind::StaticCall { args: a, .. },
                        ..
                    }) if a.is_partial());
                // (A first-class callable callback: an ordinary call for now.)
                let _ = callback_fcc;
                return None;
            }
            b"defined" => {
                // `zend_compile_func_defined`: a literal name without a
                // namespace or class part: a constant known at compile time
                // `true`, else `ZEND_DEFINED` (a cache slot).
                let ArgKind::Positional(e) = &args.args.first()?.kind else {
                    return None;
                };
                if args.args.len() != 1 {
                    return None;
                }
                // `zval_get_string` of an int or float literal too
                // (`defined(1)` names "1", with no parameter check even
                // under `strict_types`); `null`/`true`/`false` are constant
                // names, no `ZEND_AST_ZVAL`: an ordinary call.
                let name = match &e.kind {
                    ExprKind::Int(i) => ZStr::from(i.to_string().as_bytes()),
                    ExprKind::Float(f) => php_runtime::float::format_double_zstr(*f, 14, false),
                    _ => self.eval_const_expr(e)?.as_str()?.clone(),
                };
                if name.as_bytes().iter().any(|&b| b == b'\\' || b == b':') {
                    return None;
                }
                if self
                    .ct_constants
                    .as_ref()
                    .and_then(|c| c.get(name.as_bytes()))
                    .is_some()
                    || [&b"true"[..], b"false", b"null"]
                        .iter()
                        .any(|k| name.as_bytes().eq_ignore_ascii_case(k))
                {
                    return Some(Ok(Znode::Const(Value::Bool(true))));
                }
                let (at, r) = self.emit_op(
                    op::DEFINED,
                    Znode::Const(Value::Str(name)),
                    Znode::Unused,
                    true,
                );
                let slot = self.alloc_cache_slot();
                self.ops[at].extended_value = slot;
                return Some(Ok(r));
            }
            b"get_class" => {
                // `zend_compile_func_get_class`.
                return match args.args.len() {
                    0 => Some(Ok(self
                        .emit_op(op::GET_CLASS, Znode::Unused, Znode::Unused, true)
                        .1)),
                    1 => {
                        let e = one?;
                        Some(
                            self.compile_expr(e)
                                .map(|n| self.emit_op(op::GET_CLASS, n, Znode::Unused, true).1),
                        )
                    }
                    _ => None,
                };
            }
            b"get_called_class" => {
                // `zend_compile_func_get_called_class`.
                if !args.args.is_empty() {
                    return None;
                }
                return Some(Ok(self
                    .emit_op(op::GET_CALLED_CLASS, Znode::Unused, Znode::Unused, true)
                    .1));
            }
            b"array_key_exists" => {
                // `zend_compile_func_array_key_exists`: the needle, then the
                // subject.
                let [a, b] = args.args.as_slice() else {
                    return None;
                };
                let (ArgKind::Positional(ka), ArgKind::Positional(sa)) = (&a.kind, &b.kind) else {
                    return None;
                };
                return Some((|| {
                    let k = self.compile_expr(ka)?;
                    let s = self.compile_expr(sa)?;
                    Ok(self.emit_op(op::ARRAY_KEY_EXISTS, k, s, true).1)
                })());
            }
            b"in_array" => {
                // `zend_compile_func_in_array`: a constant haystack of
                // strings (and, strict, ints) as a table of its values as
                // keys; anything else an ordinary call.
                if args
                    .args
                    .iter()
                    .any(|a| !matches!(a.kind, ArgKind::Positional(_)))
                {
                    return None;
                }
                let strict = match args.args.as_slice() {
                    [_, _] => false,
                    [_, _, s] => {
                        let ArgKind::Positional(e) = &s.kind else {
                            return None;
                        };
                        if !matches!(
                            e.kind,
                            ExprKind::Int(_)
                                | ExprKind::Float(_)
                                | ExprKind::String(_)
                                | ExprKind::Const(_)
                        ) {
                            return None;
                        }
                        const_is_true(&self.eval_const_expr(e)?)?
                    }
                    _ => return None,
                };
                let ArgKind::Positional(h) = &args.args[1].kind else {
                    return None;
                };
                let ExprKind::Array { items, .. } = &h.kind else {
                    return None;
                };
                let src = self.try_ct_eval_array(items)?;
                let src = src.as_array()?;
                let mut dst = php_runtime::HashTable::with_capacity(src.len());
                for (_, v) in src.iter() {
                    match v.kind() {
                        php_runtime::Kind::Str(st)
                            if strict
                                || php_runtime::numeric::is_numeric_string(
                                    st.as_bytes(),
                                    false,
                                )
                                .is_none() =>
                        {
                            if dst.get_str(st).is_none() {
                                dst.insert_str_raw(st.clone(), Value::Bool(true));
                            }
                        }
                        php_runtime::Kind::Int(i) if strict => {
                            if dst.get_int(*i).is_none() {
                                dst.insert_int(*i, Value::Bool(true));
                            }
                        }
                        _ => return None,
                    }
                }
                let table = if src.len() > 0 {
                    Value::Array(php_runtime::ZArray::from_table(dst))
                } else {
                    Value::Array(src.clone())
                };
                let ArgKind::Positional(n) = &args.args[0].kind else {
                    return None;
                };
                return Some((|| {
                    let needle = self.compile_expr(n)?;
                    let (at, r) = self.emit_op(op::IN_ARRAY, needle, Znode::Const(table), true);
                    self.ops[at].extended_value = u32::from(strict);
                    Ok(r)
                })());
            }
            b"sprintf" => {
                // `zend_compile_func_sprintf`.
                let fmt = self.sprintf_format(args)?;
                return Some(self.compile_func_sprintf(&fmt, args));
            }
            b"printf" => {
                // `zend_compile_func_printf`: a lone constant format with no
                // `%` an `ECHO` of it, its length the result.
                let ArgKind::Positional(f) = &args.args.first()?.kind else {
                    return None;
                };
                if args.args.len() == 1 {
                    let fmt = self.eval_const_expr(f)?.as_str()?.clone();
                    if !fmt.as_bytes().contains(&b'%') {
                        let n = Znode::Const(Value::Str(fmt.clone()));
                        self.emit_op(op::ECHO, n, Znode::Unused, false);
                        return Some(Ok(Znode::Const(Value::Int(fmt.len() as i64))));
                    }
                }
                let fmt = self.sprintf_format(args)?;
                return Some((|| {
                    let rope = self.compile_func_sprintf(&fmt, args)?;
                    if let Znode::Const(v) = &rope {
                        let n = v.as_str().map_or(0, |s| s.len() as i64);
                        self.emit_op(op::ECHO, rope, Znode::Unused, false);
                        return Ok(Znode::Const(Value::Int(n)));
                    }
                    let (_, copy) = self.emit_op(op::COPY_TMP, rope.clone(), Znode::Unused, true);
                    self.emit_op(op::ECHO, rope, Znode::Unused, false);
                    Ok(self.emit_op(op::STRLEN, copy, Znode::Unused, true).1)
                })());
            }
            b"call_user_func" if !args.args.is_empty() => return Some(self.compile_func_cuf(args)),
            // `zend_compile_func_array_slice`: anything but its pattern is
            // an ordinary call.
            b"array_slice" => return self.compile_func_array_slice(args).map(Ok),
            b"call_user_func_array" if args.args.len() == 2 => {
                return Some(self.compile_func_cufa(args))
            }
            // (`zend_try_compile_special_func` failing: an ordinary call.)
            _ => return None,
        };
        // `zend_compile_func_typecheck`, `zend_compile_func_is_scalar`.
        let e = one?;
        Some(self.compile_expr(e).map(|n| {
            let (at, r) = self.emit_op(op::TYPE_CHECK, n, Znode::Unused, true);
            self.ops[at].extended_value = mask;
            r
        }))
    }

    /// `zend_compile_frameless_icall_ex`: the arguments compiled, then one
    /// `ZEND_FRAMELESS_ICALL_<arity>` on them (the third in an `OP_DATA`),
    /// its result a temporary. (The omitted arguments' defaults are not
    /// ported yet.)
    /// `zend_compile_ns_call`: `ZEND_INIT_NS_FCALL_BY_NAME` of the name in
    /// the namespace (falling back to the global `short` one when it does
    /// not exist), its arguments sent for a callee unknown at compile time,
    /// `ZEND_DO_FCALL_BY_NAME`. When the global function has a frameless
    /// form for these arguments (a read, no unpacking or named arguments,
    /// not inside another such branch), `ZEND_JMP_FRAMELESS` comes first
    /// (the lower-case name in the namespace, a cache slot): to the
    /// frameless call, compiled after the namespaced one into the same
    /// result, when the namespaced function does not exist.
    #[allow(clippy::cast_possible_truncation)]
    fn compile_ns_call(
        &mut self,
        resolved: &[u8],
        lc: ZStr,
        short: Vec<u8>,
        args: &php_parser::ast::ArgList,
        cc: bool,
        fa: bool,
    ) -> R<Znode> {
        use php_parser::ast::ArgKind;
        let plain = args
            .args
            .iter()
            .all(|a| matches!(a.kind, ArgKind::Positional(_)));
        let flf = if plain && !cc && !self.in_jmp_frameless_branch {
            self.internal
                .as_ref()
                .and_then(|f| (f.0)(&short))
                .and_then(|info| frameless_offset(&short, &info, args.args.len() as u32))
        } else {
            None
        };
        let Some(offset) = flf else {
            return self.compile_call_by_name(resolved, lc, Some(short), args);
        };
        let line = self.line;
        self.in_jmp_frameless_branch = true;
        let r = (|| {
            let (jmp_fl, _) = self.emit_op(
                op::JMP_FRAMELESS,
                Znode::Const(Value::Str(lc.clone())),
                Znode::Unused,
                false,
            );
            // (The name's tag in the unused result, so that the lookup need
            // not read the literal and its string.)
            self.ops[jmp_fl].result = crate::name_map::tag_of(lc.hash_value());
            let r = self.compile_call_by_name(resolved, lc, Some(short), args)?;
            let Znode::Tmp(t) = r else {
                return Err(unsup());
            };
            self.line = line;
            let jmp_end = self.emit_jump(0);
            let target = self.ops.len() as u32;
            self.compile_frameless_icall(
                args,
                offset,
                crate::zend_execute::FLF_FUNCTIONS[offset as usize].1,
                Some(t),
            )?;
            self.ops[jmp_fl].op2 = target;
            let slot = self.alloc_cache_slot();
            self.ops[jmp_fl].extended_value = slot;
            self.update_jump_target_to_next(jmp_end);
            if !fa {
                return Ok(r);
            }
            // `BP_VAR_FUNC_ARG`: the namespaced call's result is a `VAR`, and
            // the frameless call writes the same one (`SET_NODE(flf_icall->result,
            // result)`), so both branches send it as a variable.
            for o in &mut self.ops[jmp_fl..] {
                if o.result == t
                    && o.result_type == IS_TMP_VAR
                    && (o.opcode == op::DO_FCALL_BY_NAME
                        || (op::FRAMELESS_ICALL_0..=op::FRAMELESS_ICALL_3).contains(&o.opcode))
                {
                    o.result_type = crate::zend_op::IS_VAR;
                }
            }
            Ok(Znode::Var(t))
        })();
        self.in_jmp_frameless_branch = false;
        r
    }

    /// `zend_compile_frameless_icall_ex`: the arguments, then
    /// `ZEND_FRAMELESS_ICALL_<arity>` (the function's offset in
    /// `zend_flf_functions`), its third argument in an `OP_DATA`; its
    /// result a new temporary, or `into` (`SET_NODE(flf_icall->result)`
    /// of a `ZEND_JMP_FRAMELESS` branch).
    fn compile_frameless_icall(
        &mut self,
        args: &php_parser::ast::ArgList,
        offset: u32,
        arity: u8,
        into: Option<u32>,
    ) -> R<Znode> {
        use php_parser::ast::ArgKind;
        if args.args.len() != usize::from(arity) {
            return Err(unsup());
        }
        let line = self.line;
        let mut nodes = Vec::with_capacity(3);
        for a in &args.args {
            let ArgKind::Positional(e) = &a.kind else {
                return Err(unsup());
            };
            nodes.push(self.compile_expr(e)?);
        }
        // (`zend_compile_frameless_icall_ex` stamps the op with the call's
        // line; the line being compiled stays the last argument's.)
        let mut it = nodes.into_iter();
        let op1 = it.next().unwrap_or(Znode::Unused);
        let op2 = it.next().unwrap_or(Znode::Unused);
        let (at, r) = match into {
            None => self.emit_op(op::FRAMELESS_ICALL_0 + arity, op1, op2, true),
            Some(t) => {
                let (at, _) = self.emit_op(op::FRAMELESS_ICALL_0 + arity, op1, op2, false);
                (self.ops[at].result_type, self.ops[at].result) = (IS_TMP_VAR, t);
                (at, Znode::Tmp(t))
            }
        };
        self.ops[at].extended_value = offset;
        self.ops[at].lineno = line;
        if let Some(op3) = it.next() {
            // `zend_emit_op_data`.
            self.emit_op(op::OP_DATA, op3, Znode::Unused, false);
        }
        Ok(r)
    }

    /// `zend_compile_dynamic_call` of a callee expression (`$f()`,
    /// `(expr)()`): `ZEND_INIT_DYNAMIC_CALL` with the callee as op2, the
    /// arguments sent for a function not known at compile time, then
    /// `ZEND_DO_FCALL`. A literal callee (a name, or `"C::m"`) has its own
    /// compile, not ported yet.
    fn compile_dynamic_call(&mut self, callee: &Expr, args: &php_parser::ast::ArgList) -> R<Znode> {
        let node = self.compile_expr(callee)?;
        // A constant string that names no static method: the function by
        // name (`ZEND_INIT_FCALL_BY_NAME`, not a dynamic call), unless the
        // function forbids dynamic calls (GH-25672). (`'C::m'`, which C makes
        // `ZEND_INIT_STATIC_METHOD_CALL`, is resolved by
        // `ZEND_INIT_DYNAMIC_CALL` at run time here, as an array callee is.)
        if let Znode::Const(v) = &node {
            if let Some(s) = v.as_str().filter(|s| !names_static_method(s.as_bytes())) {
                let stripped = s.as_bytes().strip_prefix(b"\\").unwrap_or(s.as_bytes());
                if !func_forbids_dynamic_calls(stripped) {
                    let lc = ZStr::from(stripped.to_ascii_lowercase());
                    let name = stripped.to_vec();
                    return self.compile_call_by_name(&name, lc, None, args);
                }
            }
        }
        let line = self.line;
        let (init, _) = self.emit_op(op::INIT_DYNAMIC_CALL, Znode::Unused, node, false);
        self.ops[init].lineno = line;
        if args.is_partial() {
            return self.compile_call_partial(init, args, None);
        }
        let argc = self.compile_args_unknown(args)?;
        self.ops[init].extended_value = argc;
        let at = self.get_next_op_at(op::DO_FCALL, line);
        let r = self.get_temporary_variable();
        let o = &mut self.ops[at];
        (o.result_type, o.result) = (IS_TMP_VAR, r);
        Ok(Znode::Tmp(r))
    }

    /// A call by name (`INIT_FCALL_BY_NAME` with the name and its
    /// lower-case form as two literals, `zend_add_func_name_literal`;
    /// `SEND_VAL_EX`/`SEND_VAR_EX`; `DO_FCALL_BY_NAME`).
    #[allow(clippy::cast_possible_truncation)]
    fn compile_call_by_name(
        &mut self,
        name: &[u8],
        lc: ZStr,
        ns_short: Option<Vec<u8>>,
        args: &php_parser::ast::ArgList,
    ) -> R<Znode> {
        let line = self.line;
        // `ZEND_INIT_NS_FCALL_BY_NAME` for an unqualified name in a
        // namespace (`zend_add_ns_func_name_literal`: the name, its lower
        // case, the unqualified name's lower case).
        let (init, _) = self.emit_op(
            if ns_short.is_some() {
                op::INIT_NS_FCALL_BY_NAME
            } else {
                op::INIT_FCALL_BY_NAME
            },
            Znode::Unused,
            Znode::Const(Value::Str(ZStr::from(name))),
            false,
        );
        self.add_literal(Value::Str(lc));
        if let Some(short) = ns_short {
            self.add_literal(Value::Str(ZStr::from(short)));
        }
        // (For the next request: of a namespaced name the global function
        // found last, else the user function, `KeptFunction`.)
        self.ops[init].op1 = self.alloc_kept_slots(2);
        let slot = self.alloc_cache_slot();
        {
            let o = &mut self.ops[init];
            o.result = slot;
            o.lineno = line;
        }
        if args.is_partial() {
            return self.compile_call_partial(init, args, None);
        }
        let argc = self.compile_args_unknown(args)?;
        self.ops[init].extended_value = argc;
        let at = self.get_next_op_at(op::DO_FCALL_BY_NAME, line);
        let r = self.get_temporary_variable();
        let o = &mut self.ops[at];
        // Read (`BP_VAR_R`): the result a temporary (`zend_compile_call_common`).
        (o.result_type, o.result) = (IS_TMP_VAR, r);
        Ok(Znode::Tmp(r))
    }

    /// `zend_compile_func_decl` of a top-level function with untyped,
    /// by-value parameters without defaults: its op array (a `RECV` per
    /// parameter, the body, `return null;`), bound at compile time.
    #[allow(clippy::cast_possible_truncation)]
    fn compile_func_decl(&mut self, d: &php_parser::ast::FunctionDecl) -> R<()> {
        self.compile_func_decl_as(d, None)
    }

    /// [`Self::compile_func_decl`], its op array kept under `key` (a
    /// declaration's [`closure_key`], for one bound at run time) instead of
    /// its lower-case name.
    fn compile_func_decl_as(
        &mut self,
        d: &php_parser::ast::FunctionDecl,
        key: Option<ZStr>,
    ) -> R<()> {
        // (`#[\Deprecated]` and `#[\NoDiscard]` change how calls of it are
        // compiled, `ZEND_DO_FCALL_BY_NAME`: [`Self::call_notice`]. Other
        // attributes are the declaration's, not its code's.)
        // (A generator's return type is checked by the generator, not at
        // its `return`s.)
        let return_type = match &d.return_type {
            Some(_) if d.is_generator => None,
            Some(t) => Some(ret_type_of(t).ok_or_else(|| unsup())?),
            None => None,
        };
        // `zend_begin_func_decl`: the name in the namespace.
        let name = self.ns.prefix_with_ns(&d.name.name);
        let lc = match key {
            Some(k) => k,
            None => ZStr::from(name.to_ascii_lowercase().as_slice()),
        };
        if self
            .functions
            .iter()
            .any(|(n, _)| n.as_bytes() == lc.as_bytes())
        {
            let prev = self
                .record
                .functions
                .iter()
                .find(|r| !r.nested && r.lc == lc.as_bytes())
                .map_or(0, |r| r.line);
            let file = self
                .filename
                .as_ref()
                .map_or_else(String::new, ZStr::to_string_lossy);
            let dname = php_runtime::message::text(&name);
            return Err(cerr(
                format!(
                    "Cannot redeclare function {dname}() (previously declared in {file}:{prev})"
                ),
                d.span.line,
            ));
        }
        let mut f = ZendCompile {
            ns: self.ns.clone(),
            strict_types: self.strict_types,
            ticks: self.ticks,
            assertions: self.assertions,
            halt_offset: self.halt_offset,
            return_type,
            function_name: ZStr::from(name),
            declared: self.declared.clone(),
            internal: self.internal.clone(),
            no_builtins: self.no_builtins,
            precision: self.precision,
            user_fns: self.user_fns.clone(),
            ct_constants: self.ct_constants.clone(),
            filename: self.filename.clone(),
            class_decl: self.class_decl.clone(),
            declared_class: self.declared_class.clone(),
            class_const: self.class_const.clone(),
            method_on_zend: self.method_on_zend.clone(),
            closure_decl: self.closure_decl.clone(),
            func_decl: self.func_decl.clone(),
            anon_class: self.anon_class.clone(),
            // The anonymous-class counter: the body takes its numbers from
            // here (written back below, next to the record's merge).
            anon_base: self.anon_base,
            anon_next: self.anon_next,
            fn_idx_base: self.fn_idx_base + self.record.functions.len(),
            class_idx_base: self.class_idx_base + self.record.classes.len(),
            ..ZendCompile::default()
        };
        // The functions declared before it are known in its body too.
        f.functions = std::mem::take(&mut self.functions);
        f.is_generator = d.is_generator;
        f.call_notice = self.has_call_attribute(&d.attributes);
        f.deprecated = self.has_deprecated_attribute(&d.attributes);
        f.returns_ref = d.by_ref;
        let r = (|| {
            f.compile_params(&d.params)?;
            if f.is_generator {
                // (On the declaration's line when there are no parameters.)
                if d.params.is_empty() {
                    f.line = d.name.span.line;
                }
                f.emit_op(op::GENERATOR_CREATE, Znode::Unused, Znode::Unused, false);
            }
            f.folded = folded_locals(&d.params, &d.body);
            for s in &d.body {
                f.compile_stmt(s)?;
            }
            // `CG(zend_lineno) = decl->end_lineno`.
            f.line = d.end_line;
            f.emit_final_return(false);
            f.resolve_brk_cont()?;
            f.dce_unused_statics();
            Ok(())
        })();
        self.functions = std::mem::take(&mut f.functions);
        // The anonymous-class numbers the body consumed continue with the
        // next declaration of this pass (also on the error path: the body
        // may have taken numbers before it failed).
        self.anon_next = f.anon_next;
        r?;
        // The function body's own nested declarations (a function, class,
        // closure or anonymous class declared inside it) merge into the
        // enclosing record first: the old compiler compiles the body
        // before `add_function` (`zend_compile_func_decl`), so a nested
        // declaration lands before the function that encloses it. A
        // failed body records nothing — the old compiler's `add_function`
        // is after the body's compile too, so its `?` drops the record.
        self.record.merge_child(std::mem::take(&mut f.record));
        self.functions.push((lc, f));
        Ok(())
    }

    /// The environment the old unit's file is compiled in.
    #[must_use]
    pub fn env(
        internal: Option<InternalLookup>,
        ct_constants: Option<crate::compiler::CtConstants>,
        filename: Option<ZStr>,
        declared_class: Option<ClassLookup>,
        class_decl: Option<ClassDeclLookup>,
        class_const: Option<ClassConstLookup>,
    ) -> ZendCompile {
        ZendCompile {
            internal,
            ct_constants,
            filename,
            declared_class,
            class_decl,
            class_const,
            ..ZendCompile::default()
        }
    }

    /// Compiles a function declaration's body, merging its nested records into
    /// `self.record` and returning the compiled child without pushing it onto
    /// `self.functions` yet (lets standalone nested-function compilation assign
    /// `idx` after nested declarations take their slots).
    fn compile_func_decl_body(&mut self, d: &php_parser::ast::FunctionDecl) -> R<ZendCompile> {
        let return_type = match &d.return_type {
            Some(_) if d.is_generator => None,
            Some(t) => Some(ret_type_of(t).ok_or_else(|| unsup())?),
            None => None,
        };
        let name = self.ns.prefix_with_ns(&d.name.name);
        let mut f = ZendCompile {
            ns: self.ns.clone(),
            strict_types: self.strict_types,
            ticks: self.ticks,
            assertions: self.assertions,
            halt_offset: self.halt_offset,
            return_type,
            function_name: ZStr::from(name),
            declared: self.declared.clone(),
            internal: self.internal.clone(),
            no_builtins: self.no_builtins,
            precision: self.precision,
            user_fns: self.user_fns.clone(),
            ct_constants: self.ct_constants.clone(),
            filename: self.filename.clone(),
            class_decl: self.class_decl.clone(),
            declared_class: self.declared_class.clone(),
            class_const: self.class_const.clone(),
            method_on_zend: self.method_on_zend.clone(),
            closure_decl: self.closure_decl.clone(),
            func_decl: self.func_decl.clone(),
            anon_class: self.anon_class.clone(),
            anon_base: self.anon_base,
            anon_next: self.anon_next,
            fn_idx_base: self.fn_idx_base + self.record.functions.len(),
            class_idx_base: self.class_idx_base + self.record.classes.len(),
            ..ZendCompile::default()
        };
        f.functions = std::mem::take(&mut self.functions);
        f.is_generator = d.is_generator;
        f.call_notice = self.has_call_attribute(&d.attributes);
        f.deprecated = self.has_deprecated_attribute(&d.attributes);
        f.returns_ref = d.by_ref;
        let r = (|| {
            f.compile_params(&d.params)?;
            if f.is_generator {
                if d.params.is_empty() {
                    f.line = d.name.span.line;
                }
                f.emit_op(op::GENERATOR_CREATE, Znode::Unused, Znode::Unused, false);
            }
            f.folded = folded_locals(&d.params, &d.body);
            for s in &d.body {
                f.compile_stmt(s)?;
            }
            f.line = d.end_line;
            f.emit_final_return(false);
            f.resolve_brk_cont()?;
            f.dce_unused_statics();
            Ok(())
        })();
        self.functions = std::mem::take(&mut f.functions);
        self.anon_next = f.anon_next;
        r?;
        self.record.merge_child(std::mem::take(&mut f.record));
        Ok(f)
    }

    /// Take the declaration record out of this pass — the declarations it
    /// recorded as it compiled — for the merge hub in [`crate::include`]
    /// to fold into the file's record (a method body's compiler is
    /// consumed by its `build_op_array`; the record must survive it).
    pub(crate) fn take_record(&mut self) -> DeclRecorder {
        std::mem::take(&mut self.record)
    }

    /// Merge a child pass's record into this one (see
    /// [`DeclRecorder::merge_child`]): a function, method or closure
    /// body's declarations join the enclosing pass's.
    pub(crate) fn merge_record(&mut self, child: DeclRecorder) {
        self.record.merge_child(child);
    }

    /// A constant expression (a class constant's, a property's or
    /// parameter's default, an enum case's value, an attribute's argument)
    /// compiled as the body of a nameless function returning it, with the
    /// names `ns` holds and, for a class member's, the class (`self::`,
    /// `__CLASS__`). C evaluates the AST (`zend_ast_evaluate`); here the
    /// expression runs on C's ops in the class's scope
    /// (`Vm::eval_const_expr`).
    ///
    /// A closure in it (`zend_compile_const_expr_closure`: static, without
    /// `use`, which the old compiler checks) is compiled with it and found
    /// through `closure_decl`; the expression's
    /// `ZEND_DECLARE_LAMBDA_FUNCTION` makes it in the scope the expression
    /// is evaluated in (`ZEND_AST_OP_ARRAY`: `zend_create_closure(result,
    /// func, scope, scope, NULL)`).
    ///
    /// # Errors
    /// [`Unsupported`] for what is not ported yet.
    /// Compiles a constant expression directly on C's ops without any
    /// pre-built legacy closure lookup table (`decl_builder` / `DeclMeta`).
    #[allow(clippy::too_many_arguments)]
    pub fn compile_const_expr_standalone(
        e: &Expr,
        ns: NsCtx,
        filename: ZStr,
        class: Option<(ZStr, bool)>,
        strict_types: bool,
        in_closure: bool,
        prop_name: Option<ZStr>,
        function_name: ZStr,
        method_const: ZStr,
        attr_owner: Option<String>,
    ) -> R<ZendCompile> {
        let mut f = ZendCompile {
            ns,
            strict_types,
            closure_decl: None,
            in_closure,
            prop_name,
            function_const: Some(function_name),
            method_const: Some(method_const),
            attr_owner,
            const_expr: true,
            filename: Some(filename),
            class_lc: class
                .as_ref()
                .map(|(n, _)| n.as_bytes().to_ascii_lowercase()),
            in_trait: class.as_ref().is_some_and(|(_, t)| *t),
            class_name: class.map(|(n, _)| n),
            this_ok: false,
            ..ZendCompile::default()
        };
        f.line = e.span.line;
        let n = f.compile_expr(e)?;
        f.line = e.span.line;
        f.emit_op(op::RETURN, n, Znode::Unused, false);
        f.emit_final_return(false);
        f.resolve_brk_cont()?;
        #[allow(clippy::cast_possible_truncation)]
        f.const_expr_ranges.push((0, f.ops.len() as u32));
        Ok(f)
    }

    #[allow(clippy::too_many_arguments)] // the compile context of a constant expression
    pub fn compile_const_expr(
        e: &Expr,
        ns: NsCtx,
        filename: ZStr,
        class: Option<(ZStr, bool)>,
        strict_types: bool,
        closure_decl: Option<ClosureDeclLookup>,
        in_closure: bool,
        prop_name: Option<ZStr>,
        function_name: ZStr,
        method_const: ZStr,
    ) -> R<ZendCompile> {
        let mut f = ZendCompile {
            ns,
            strict_types,
            closure_decl,
            in_closure,
            prop_name,
            // `CG(active_op_array)`'s name (`__FUNCTION__`), and what
            // `__METHOD__` is there.
            function_const: Some(function_name),
            method_const: Some(method_const),
            const_expr: true,
            filename: Some(filename),
            class_lc: class
                .as_ref()
                .map(|(n, _)| n.as_bytes().to_ascii_lowercase()),
            in_trait: class.as_ref().is_some_and(|(_, t)| *t),
            class_name: class.map(|(n, _)| n),
            this_ok: false,
            ..ZendCompile::default()
        };
        f.line = e.span.line;
        let n = f.compile_expr(e)?;
        f.line = e.span.line;
        f.emit_op(op::RETURN, n, Znode::Unused, false);
        f.emit_final_return(false);
        f.resolve_brk_cont()?;
        #[allow(clippy::cast_possible_truncation)]
        f.const_expr_ranges.push((0, f.ops.len() as u32));
        Ok(f)
    }

    /// A compiler for the methods of a file whose main script compiled: the
    /// same environment, the file's functions known by name.
    #[must_use]
    /// Current global declaration counts `(functions, classes)` for setting
    /// child-pass index bases in standalone mode.
    pub(crate) fn record_counts(&self) -> (usize, usize) {
        (
            self.fn_idx_base + self.record.functions.len(),
            self.class_idx_base + self.record.classes.len(),
        )
    }

    pub fn method_env(&self) -> ZendCompile {
        ZendCompile {
            ns: self.ns.clone(),
            internal: self.internal.clone(),
            no_builtins: self.no_builtins,
            precision: self.precision,
            user_fns: self.user_fns.clone(),
            ct_constants: self.ct_constants.clone(),
            filename: self.filename.clone(),
            class_decl: self.class_decl.clone(),
            declared_class: self.declared_class.clone(),
            class_const: self.class_const.clone(),
            method_on_zend: self.method_on_zend.clone(),
            closure_decl: self.closure_decl.clone(),
            func_decl: self.func_decl.clone(),
            anon_class: self.anon_class.clone(),
            declared: self.declared.clone(),
            // The anonymous-class counter: the file's methods take their
            // numbers from here (each method's write-back folds into this
            // env, and the main script continues from it).
            anon_base: self.anon_base,
            anon_next: self.anon_next,
            fn_idx_base: self.fn_idx_base + self.record.functions.len(),
            class_idx_base: self.class_idx_base + self.record.classes.len(),
            strict_types: self.strict_types,
            ticks: self.ticks,
            assertions: self.assertions,
            halt_offset: self.halt_offset,
            ..ZendCompile::default()
        }
    }

    /// `zend_compile_func_decl` of a method (its body on C's ops): the
    /// parameters as a function's, `$this` the frame's object unless it is
    /// static. Untyped, by-value parameters without defaults only, as for
    /// functions.
    ///
    /// # Errors
    /// [`Unsupported`] for what is not ported yet.
    #[allow(clippy::cast_possible_truncation)]
    pub fn compile_method(
        &self,
        class_lc: &[u8],
        m: &php_parser::ast::MethodDecl,
    ) -> R<ZendCompile> {
        if self.class_name.is_none() {
            return Err(unsup());
        }
        let Some(body) = &m.body else {
            return Err(unsup());
        };
        // (As a function's: `#[\\Deprecated]`, `#[\\NoDiscard]` and a
        // by-reference generator compile as any other method for now.)
        let return_type = match &m.return_type {
            Some(t) => Some(ret_type_of(t).ok_or_else(|| unsup())?),
            // `__toString()` returns `string` when it declares nothing
            // (`zend_compile_params`' fallback return type).
            None if m.name.name.eq_ignore_ascii_case(b"__tostring") => Some(RetType {
                mask: 1 << php_runtime::ty::STRING,
                void: false,
                never: false,
                mixed: false,
            }),
            None => None,
        };
        let is_static = m.modifiers.contains(php_parser::ast::Modifiers::STATIC);
        let mut f = ZendCompile {
            ns: self.ns.clone(),
            strict_types: self.strict_types,
            ticks: self.ticks,
            assertions: self.assertions,
            halt_offset: self.halt_offset,
            return_type,
            function_name: ZStr::from(&m.name.name[..]),
            internal: self.internal.clone(),
            no_builtins: self.no_builtins,
            precision: self.precision,
            user_fns: self.user_fns.clone(),
            ct_constants: self.ct_constants.clone(),
            filename: self.filename.clone(),
            class_decl: self.class_decl.clone(),
            declared_class: self.declared_class.clone(),
            class_const: self.class_const.clone(),
            method_on_zend: self.method_on_zend.clone(),
            closure_decl: self.closure_decl.clone(),
            func_decl: self.func_decl.clone(),
            anon_class: self.anon_class.clone(),
            declared: self.declared.clone(),
            // The anonymous-class counter: the method's body takes its
            // numbers from here (the caller writes the final value back
            // before `build_op_array` consumes the compiler).
            anon_base: self.anon_base,
            anon_next: self.anon_next,
            fn_idx_base: self.fn_idx_base,
            class_idx_base: self.class_idx_base,
            this_ok: !is_static,
            in_trait: self.in_trait,
            class_lc: Some(class_lc.to_vec()),
            class_name: self.class_name.clone(),
            class_methods: self.class_methods.clone(),
            class_consts: self.class_consts.clone(),
            // A hook's method is `$prop::get` or `$prop::set`
            // (`zend_compile_property_hooks`: `active_property_info_name`).
            prop_name: m.name.name.strip_prefix(b"$").and_then(|n| {
                n.iter()
                    .position(|&b| b == b':')
                    .map(|i| ZStr::from(&n[..i]))
            }),
            ..ZendCompile::default()
        };
        f.is_generator = m.is_generator;
        f.returns_ref = m.by_ref;
        if f.is_generator {
            f.return_type = None;
        }
        f.compile_params(&m.params)?;
        if f.is_generator {
            // (The deprecation of a generator constructor or destructor is
            // the old compiler's.)
            if m.params.is_empty() {
                f.line = m.name.span.line;
            }
            f.emit_op(op::GENERATOR_CREATE, Znode::Unused, Znode::Unused, false);
        }
        f.folded = folded_locals(&m.params, body);
        for s in body {
            f.compile_stmt(s)?;
        }
        f.line = m.end_line;
        f.emit_final_return(false);
        f.resolve_brk_cont()?;
        f.dce_unused_statics();
        Ok(f)
    }

    /// `zend_compile_params` of by-value, non-variadic parameters (a type's
    /// mask filled in from the old unit's when attached): a `ZEND_RECV` per
    /// required one, a `ZEND_RECV_INIT` with its literal default (a cache
    /// slot) per optional one; `required_num_args` the last required's.
    /// (A default naming a constant stays a constant expression in C: not
    /// ported yet.)
    #[allow(clippy::cast_possible_truncation)]
    fn compile_params(&mut self, params: &[php_parser::ast::Param]) -> R<()> {
        // A default before a required parameter makes it required
        // (deprecated at compile time): not ported yet.
        let last_required = params
            .iter()
            .rposition(|p| p.default.is_none() && !p.variadic);
        for (i, p) in params.iter().enumerate() {
            let promoted = !p.modifiers.is_empty() || p.hooks.is_some();
            if (p.variadic && (promoted || p.default.is_some()))
                || !is_simple_cv(&p.name.name)
                || (promoted && !self.this_ok)
            {
                return Err(unsup());
            }
            self.line = p.name.span.line;
            let cv = self.lookup_cv_w(&p.name.name);
            // (`recv_took_class`; the low bit tells the slot from none.)
            let takes_a_class = p.ty.as_ref().is_some_and(names_a_class);
            if p.variadic {
                // `ZEND_RECV_VARIADIC` (the last parameter; not counted in
                // `num_args`, `ZEND_ACC_VARIADIC`).
                let at = self.get_next_op(op::RECV_VARIADIC);
                if takes_a_class {
                    self.ops[at].extended_value = self.alloc_kept_slots(1) | 1;
                }
                let o = &mut self.ops[at];
                o.op1 = i as u32 + 1;
                (o.result_type, o.result) = (IS_CV, cv);
                self.variadic = true;
                continue;
            }
            match &p.default {
                None => {
                    let at = self.get_next_op(op::RECV);
                    if takes_a_class {
                        self.ops[at].extended_value = self.alloc_kept_slots(1) | 1;
                    }
                    let o = &mut self.ops[at];
                    o.op1 = i as u32 + 1;
                    // `MAY_BE_ANY` (`ZEND_RECV_NOTYPE`) until the type's mask
                    // is filled in.
                    o.op2 = 0x3fe;
                    (o.result_type, o.result) = (IS_CV, cv);
                    self.required_num_args = i as u32 + 1;
                }
                Some(_) if last_required.is_some_and(|r| i < r) => {
                    // An optional parameter before a required one: required,
                    // its default dropped (the deprecation is the old
                    // compiler's).
                    let at = self.get_next_op(op::RECV);
                    let o = &mut self.ops[at];
                    o.op1 = i as u32 + 1;
                    o.op2 = 0x3fe;
                    (o.result_type, o.result) = (IS_CV, cv);
                    self.required_num_args = i as u32 + 1;
                }
                Some(d) => {
                    // A literal default, or a constant expression evaluated
                    // when the argument is missing (`IS_CONSTANT_AST`: here
                    // an unused `op2`, the expression the parameter's
                    // `arg_info`, its value cached in two slots).
                    let (op2, slots) = match literal_default(d) {
                        Some(v) => (Znode::Const(v), 1),
                        None => (Znode::Unused, 2),
                    };
                    let (at, _) = self.emit_op(op::RECV_INIT, Znode::Unused, op2, false);
                    // `ctx.had_side_effects` (a `new` in the expression): its
                    // value never cached.
                    if slots == 2 && has_new(d) {
                        self.ops[at].op2 = 1;
                    }
                    let slot = self.alloc_cache_slot();
                    if slots == 2 {
                        self.alloc_cache_slot();
                    }
                    let o = &mut self.ops[at];
                    o.op1 = i as u32 + 1;
                    (o.result_type, o.result) = (IS_CV, cv);
                    // (A literal's slot is not used: here is the mask of the
                    // types that pass at a glance, as `ZEND_RECV`'s op2,
                    // filled in for a typed parameter with its `arg_info`.)
                    o.extended_value = if slots == 2 { slot } else { u32::MAX };
                }
            }
        }
        self.num_args = params.len() as u32 - u32::from(self.variadic);
        self.ref_params = params.iter().map(|p| p.by_ref).collect();
        // `ZEND_ACC_HAS_TYPE_HINTS` is set for a parameter's type only, not
        // the return type's (`zend_compile_func_decl`).
        self.param_type_hints = params.iter().any(|p| p.ty.is_some());
        // `$this->prop = $prop` for each promoted property, on its line
        // (`ZEND_ASSIGN_OBJ`, or `ZEND_ASSIGN_OBJ_REF` for a parameter
        // taken by reference; three cache slots, the variable as its
        // `OP_DATA`).
        for p in params
            .iter()
            .filter(|p| !p.modifiers.is_empty() || p.hooks.is_some())
        {
            self.line = p.span.line;
            let cv = Znode::Cv(self.lookup_cv(&p.name.name));
            let (at, _) = self.emit_op(
                if p.by_ref {
                    op::ASSIGN_OBJ_REF
                } else {
                    op::ASSIGN_OBJ
                },
                Znode::Unused,
                Znode::Const(Value::Str(ZStr::from(&p.name.name[..]))),
                false,
            );
            let slot = self.alloc_kept_slots(3);
            self.ops[at].extended_value = slot;
            self.emit_op(op::OP_DATA, cv, Znode::Unused, false);
        }
        Ok(())
    }

    /// `zend_compile_stmt`, the first statement it cannot compile noted
    /// ([`unsupported_line`]).
    fn compile_stmt(&mut self, s: &Stmt) -> R<()> {
        let r = self.compile_stmt_inner(s);
        if r.is_err() {
            UNSUPPORTED_LINE.with(|l| {
                if l.get() == 0 {
                    l.set(s.span.line);
                }
            });
        }
        // `FC(declarables).ticks && !zend_is_unticked_stmt(ast)`.
        if r.is_ok()
            && self.ticks != 0
            && !matches!(s.kind, StmtKind::Block(_) | StmtKind::Label(_))
        {
            self.emit_tick();
        }
        r
    }

    /// The tick between two statements C's parser makes of one of ours
    /// (`echo a, b;`, `global $a, $b;`, `static $a, $b;`, `unset($a, $b);`:
    /// a statement list each): before every element but the first.
    fn tick_between(&mut self, i: usize) {
        if i > 0 && self.ticks != 0 {
            self.emit_tick();
        }
    }

    /// `zend_emit_tick`: `ZEND_TICKS` with N in `extended_value`, unless
    /// the op before it is one (the statement `declare()` is of).
    fn emit_tick(&mut self) {
        if self.ops.last().is_some_and(|o| o.opcode == op::TICKS) {
            return;
        }
        let at = self.get_next_op(op::TICKS);
        self.ops[at].extended_value = self.ticks;
    }

    /// [`ZendCompile::compile_stmt`]'s body.
    fn compile_stmt_inner(&mut self, s: &Stmt) -> R<()> {
        self.line = s.span.line;
        match &s.kind {
            StmtKind::Label(id) => {
                if self.labels.iter().any(|(n, _, _)| **n == *id.name) {
                    return Err(cerr(
                        format!("Label '{}' already defined", id.as_str_lossy()),
                        s.span.line,
                    ));
                }
                self.labels.push((
                    id.name.to_vec(),
                    self.current_brk_cont,
                    self.ops.len() as u32,
                ));
                Ok(())
            }
            StmtKind::Goto(id) => {
                // `zend_compile_goto`: every enclosing loop's variable freed
                // (and `finally` called), then `ZEND_GOTO` of the label (a
                // literal) with the number of those ops in `op1` and the
                // loop it is in; `pass_two` makes it a jump and drops the
                // frees of the loops the label is in.
                let opnum_start = self.ops.len();
                self.handle_loops_and_finally_ex(self.loop_vars.len() + 1, None, false);
                self.line = s.span.line;
                let (at, _) = self.emit_op(
                    ZEND_GOTO,
                    Znode::Unused,
                    Znode::Const(Value::Str(ZStr::from(&id.name[..]))),
                    false,
                );
                let o = &mut self.ops[at];
                o.op1 = (at - opnum_start) as u32;
                o.extended_value = self.current_brk_cont.map_or(u32::MAX, |c| c as u32);
                Ok(())
            }
            StmtKind::Function(d) => {
                // `zend_compile_func_decl` of a function declared inside a
                // block or a function (`FUNC_DECL_LEVEL_NESTED`):
                // `ZEND_DECLARE_FUNCTION` on the declaration's line, its
                // lower-case name a literal and `op2` its declaration, then
                // its body compiled and kept by that declaration. It is bound
                // when the op runs: calls are by name until then.
                let lc = self.ns.prefix_with_ns(&d.name.name).to_ascii_lowercase();
                let preset_idx = match self.func_decl.as_ref() {
                    Some(f) => Some((f.0)(&lc, d.span.line).ok_or_else(|| unsup())?),
                    None => None,
                };
                self.line = d.span.line;
                let (at, _) = self.emit_op(
                    op::DECLARE_FUNCTION,
                    Znode::Const(Value::Str(ZStr::from(lc.clone()))),
                    Znode::Unused,
                    false,
                );
                let idx = if let Some(idx) = preset_idx {
                    self.ops[at].op2 = idx;
                    self.compile_func_decl_as(d, Some(closure_key(idx)))?;
                    idx
                } else {
                    let f = self.compile_func_decl_body(d)?;
                    let idx = u32::try_from(self.fn_idx_base + self.record.functions.len())
                        .map_err(|_| unsup())?;
                    let key = closure_key(idx);
                    if self
                        .functions
                        .iter()
                        .any(|(n, _)| n.as_bytes() == key.as_bytes())
                    {
                        return Err(unsup());
                    }
                    self.ops[at].op2 = idx;
                    self.functions.push((key, f));
                    idx
                };
                self.record.functions.push(FnRecord {
                    lc,
                    name: self.ns.prefix_with_ns(&d.name.name),
                    line: d.span.line,
                    idx: Some(idx),
                    uses: None,
                    start: d.span.start,
                    nested: true,
                });
                Ok(())
            }
            StmtKind::Expr(Expr {
                kind: ExprKind::Throw(v),
                ..
            }) => {
                // `zend_compile_throw` with no result. The statement case
                // (`ZEND_AST_THROW` in `zend_compile_stmt`) is
                // `zend_compile_expr(NULL, ast)`: the operand's compile
                // leaves the line the op is emitted on (`zend_ast_create_1`
                // gives the throw node the operand's line), so no reset to
                // the statement's own line.
                let n = self.compile_expr(v)?;
                self.emit_op(op::THROW, n, Znode::Unused, false);
                Ok(())
            }
            StmtKind::Expr(Expr {
                kind: ExprKind::Assign { target, value },
                ..
            }) if matches!(target.kind, ExprKind::Array { .. }) => {
                // `zend_compile_assign` with `stmt`: no result.
                let ExprKind::Array { items, syntax } = &target.kind else {
                    unreachable!("an array target")
                };
                self.compile_list_assign_expr(items, *syntax, value, true)
                    .map(drop)
            }
            StmtKind::Expr(
                e @ Expr {
                    kind: ExprKind::AssignRef { .. },
                    ..
                },
            ) => {
                // `zend_compile_assign_ref(NULL, ast, BP_VAR_R)`.
                self.assign_ref_stmt = true;
                let n = self.compile_expr(e);
                self.assign_ref_stmt = false;
                self.do_free(&n?)
            }
            StmtKind::Expr(e) => {
                let n = self.compile_expr(e)?;
                self.do_free(&n)
            }
            StmtKind::Block(stmts) => stmts.iter().try_for_each(|s| self.compile_stmt(s)),
            StmtKind::While { cond, body } => {
                // `zend_compile_while`.
                let opnum_jmp = self.emit_jump(0);
                self.begin_loop(op::NOP, None);
                let opnum_start = self.ops.len();
                self.compile_stmt(body)?;
                let opnum_cond = self.ops.len();
                #[allow(clippy::cast_possible_truncation)]
                {
                    self.ops[opnum_jmp].op1 = opnum_cond as u32;
                }
                let c = self.compile_expr(cond)?;
                self.emit_cond_jump(op::JMPNZ, c, opnum_start);
                self.end_loop(opnum_cond);
                Ok(())
            }
            StmtKind::If {
                branches,
                else_branch,
            } => {
                // `zend_compile_if`.
                let mut jmp_opnums = Vec::new();
                let last = branches.len() - 1 + usize::from(else_branch.is_some());
                for (i, b) in branches.iter().enumerate() {
                    let c = self.compile_expr(&b.cond)?;
                    let opnum_jmpz = self.emit_cond_jump(op::JMPZ, c, 0);
                    self.compile_stmt(&b.body)?;
                    if i != last {
                        self.line = b.span.line;
                        jmp_opnums.push(self.emit_jump(0));
                    }
                    self.update_jump_target_to_next(opnum_jmpz);
                }
                if let Some(e) = else_branch {
                    self.compile_stmt(e)?;
                }
                for j in jmp_opnums {
                    self.update_jump_target_to_next(j);
                }
                Ok(())
            }
            StmtKind::For {
                init,
                cond,
                step,
                body,
            } => {
                // `zend_compile_for`.
                let r = self.compile_for_expr_list(init)?;
                self.do_free(&r)?;
                let opnum_jmp = self.emit_jump(0);
                self.begin_loop(op::NOP, None);
                let opnum_start = self.ops.len();
                self.compile_stmt(body)?;
                let opnum_loop = self.ops.len();
                let r = self.compile_for_expr_list(step)?;
                self.do_free(&r)?;
                self.update_jump_target_to_next(opnum_jmp);
                let c = self.compile_for_expr_list(cond)?;
                self.emit_cond_jump(op::JMPNZ, c, opnum_start);
                self.end_loop(opnum_loop);
                Ok(())
            }
            StmtKind::Global(vars) => {
                // `zend_compile_global_var` of a plain variable:
                // `ZEND_BIND_GLOBAL` (the name, a cache slot); at file scope
                // the variable is the global itself (the table's
                // `IS_INDIRECT` slot), made a reference. An auto global or a
                // variable variable, which `zend_try_compile_cv` makes no
                // compiled variable: [`Self::compile_global_var_by_name`].
                for (i, v) in vars.iter().enumerate() {
                    self.tick_between(i);
                    if let ExprKind::Var(VarName::Expr(name)) = &v.kind {
                        self.compile_global_var_var(name, v.span.line)?;
                        continue;
                    }
                    let ExprKind::Var(VarName::Name(n)) = &v.kind else {
                        return Err(unsup());
                    };
                    // (`global $this` is a compile error, "Cannot use $this
                    // as global variable", which the declarations compiler
                    // raises first.)
                    if &*n.name == b"this" {
                        return Err(unsup());
                    }
                    if !is_simple_cv(&n.name) {
                        let name = Znode::Const(Value::Str(ZStr::from(&n.name[..])));
                        self.compile_global_var_by_name(name, v.span.line)?;
                        continue;
                    }
                    self.line = v.span.line;
                    let cv = self.lookup_cv_w(&n.name);
                    let (at, _) = self.emit_op(
                        op::BIND_GLOBAL,
                        Znode::Cv(cv),
                        Znode::Const(Value::Str(ZStr::from(&n.name[..]))),
                        false,
                    );
                    let slot = self.alloc_cache_slot();
                    self.ops[at].extended_value = slot;
                }
                Ok(())
            }
            StmtKind::Static(vars) => {
                for (i, sv) in vars.iter().enumerate() {
                    self.tick_between(i);
                    self.compile_static_var(sv)?;
                }
                Ok(())
            }
            StmtKind::Echo(exprs) => {
                // `zend_compile_echo`, one per expression (C's parser makes
                // `echo a, b;` two statements, each on its expression's
                // line, `zend_compile_stmt`): `ZEND_ECHO` on the line the
                // expression's compile left (a multi-line call's last
                // argument's).
                for (i, e) in exprs.iter().enumerate() {
                    self.tick_between(i);
                    self.line = e.span.line;
                    let n = self.compile_expr(e)?;
                    self.emit_op(op::ECHO, n, Znode::Unused, false);
                }
                Ok(())
            }
            StmtKind::DoWhile { body, cond } => {
                // `zend_compile_do_while`.
                self.begin_loop(op::NOP, None);
                let opnum_start = self.ops.len();
                self.compile_stmt(body)?;
                let opnum_cond = self.ops.len();
                let c = self.compile_expr(cond)?;
                self.emit_cond_jump(op::JMPNZ, c, opnum_start);
                self.end_loop(opnum_cond);
                Ok(())
            }
            StmtKind::Unset(vars) => {
                // `zend_compile_unset`, one per variable.
                for (i, v) in vars.iter().enumerate() {
                    self.tick_between(i);
                    self.line = v.span.line;
                    // `unset($GLOBALS[name])` (`is_global_var_fetch`) and of an
                    // auto global: `ZEND_UNSET_VAR` of the name with
                    // `ZEND_FETCH_GLOBAL`.
                    let global_name = match &v.kind {
                        ExprKind::Dim {
                            base,
                            index: Some(index),
                        } if is_globals_fetch(base) => Some(self.compile_global_name(index)?),
                        ExprKind::Var(VarName::Name(n)) if is_auto_global(&n.name) => {
                            Some(Znode::Const(Value::Str(ZStr::from(&n.name[..]))))
                        }
                        _ => None,
                    };
                    if let Some(name) = global_name {
                        // (On the line the name's compile left.)
                        let (at, _) = self.emit_op(op::UNSET_VAR, name, Znode::Unused, false);
                        self.ops[at].extended_value = ZEND_FETCH_GLOBAL;
                        continue;
                    }
                    // `unset($$name)`: `ZEND_UNSET_VAR` in the frame's symbol
                    // table.
                    if let ExprKind::Var(VarName::Expr(name)) = &v.kind {
                        let (n, ext) = self.compile_var_name(name)?;
                        let (at, _) = self.emit_op(op::UNSET_VAR, n, Znode::Unused, false);
                        self.ops[at].extended_value = ext;
                        continue;
                    }
                    match &v.kind {
                        ExprKind::Var(VarName::Name(n)) if is_simple_cv(&n.name) => {
                            let cv = Znode::Cv(self.lookup_cv(&n.name));
                            self.emit_op(op::UNSET_CV, cv, Znode::Unused, false);
                        }
                        ExprKind::Dim {
                            base,
                            index: Some(index),
                        } => {
                            // `zend_compile_dim` for `BP_VAR_UNSET` made
                            // `ZEND_UNSET_DIM`: its container a compiled
                            // variable, or fetched (delayed) with
                            // `ZEND_FETCH_*_UNSET`: an element, a property,
                            // `$$name`, an auto global.
                            let mut delayed = Vec::new();
                            let var =
                                self.delayed_compile_var_w(base, &mut delayed, FETCH_UNSET)?;
                            let (dim, orig) = numeric_dim(self.compile_expr(index)?);
                            self.emit_delayed_w(delayed);
                            // (The op keeps the line the offset's compile
                            // left.)
                            let (at, _) = self.emit_op(op::UNSET_DIM, var, dim, false);
                            self.numeric_dim_original(at, orig);
                        }
                        ExprKind::Prop {
                            object,
                            name: pname,
                            nullsafe: false,
                        } => {
                            // `ZEND_UNSET_OBJ` of a compiled variable's or
                            // `$this`'s property (any other container
                            // fetched with `ZEND_FETCH_*_UNSET`, delayed): its
                            // name a literal (three cache slots), or compiled
                            // after the container (`$o->$name`).
                            let mut delayed = Vec::new();
                            let var =
                                self.delayed_prop_container(object, &mut delayed, FETCH_UNSET)?;
                            let key = match pname {
                                php_parser::ast::MemberName::Ident(id) => {
                                    // (`zend_compile_expr` of the name.)
                                    self.line = id.span.line;
                                    Znode::Const(Value::Str(ZStr::from(&id.name[..])))
                                }
                                php_parser::ast::MemberName::Expr(e) => {
                                    match self.compile_expr(e)? {
                                        Znode::Const(c) => Znode::Const(Value::Str(
                                            self.ct_to_zstr(&c).ok_or_else(|| unsup())?,
                                        )),
                                        k => k,
                                    }
                                }
                            };
                            self.emit_delayed_w(delayed);
                            // (`zend_compile_prop`: the op keeps the line
                            // the name's compile left.)
                            let slots = matches!(key, Znode::Const(_));
                            let (at, _) = self.emit_op(op::UNSET_OBJ, var, key, false);
                            if slots {
                                let slot = self.alloc_kept_slots(3);
                                self.ops[at].extended_value = slot;
                            }
                        }
                        // `zend_compile_static_prop` for `BP_VAR_UNSET`
                        // made `ZEND_UNSET_STATIC_PROP` (its error).
                        ExprKind::StaticProp { class, name, .. } => {
                            self.compile_static_prop(class, name, op::UNSET_STATIC_PROP)?;
                        }
                        _ => return Err(unsup()),
                    }
                }
                Ok(())
            }
            StmtKind::Try {
                body,
                catches,
                finally,
            } => self.compile_try(body, catches, finally.as_deref()),
            StmtKind::Class(d) => {
                // `zend_compile_class_decl` of a class not bound early:
                // `ZEND_DECLARE_CLASS` (its lower-case name, its parent's),
                // binding the old unit's declaration when the statement
                // runs.
                let Some(name) = &d.name else {
                    return Err(unsup());
                };
                let mut lc = self.ns.prefix_with_ns(&name.name);
                lc.make_ascii_lowercase();
                let idx = match self.class_decl.as_ref() {
                    Some(f) => (f.0)(&lc, s.span.line).ok_or_else(|| unsup())?,
                    None => u32::try_from(self.class_idx_base + self.record.classes.len())
                        .map_err(|_| unsup())?,
                };
                let parent = match &d.extends {
                    Some(p) => Znode::Const(Value::Str(ZStr::from(self.plain_class_name(p)?))),
                    None => Znode::Unused,
                };
                let (at, _) = self.emit_op(
                    op::DECLARE_CLASS,
                    Znode::Const(Value::Str(ZStr::from(lc))),
                    parent,
                    false,
                );
                self.ops[at].extended_value = idx;
                // The record keeps the name as declared (namespace-prefixed,
                // not lower-cased) as the old unit's `ClassDecl` does: the
                // op's literal is the lower-case form, the record the
                // declaration's own.
                //
                // `nested: true`: this is the statement path, reached for a
                // class inside a block, a condition or another declaration's
                // body — and for a top-level class the early-binding did not
                // bind (`early_bound` lookup miss). A top-level class the
                // old compiler hoisted but `declare_hoisted` could not bind
                // (its parent, interface or trait never became available)
                // lands here too: it is in the old unit's `hoisted_classes`,
                // but the bind loop skips it either way (not bindable), so
                // the builder leaving it out of `hoisted_classes` is
                // unobservable. Everything else reaching here is never
                // hoisted at all (nested classes are not top-level).
                self.record.classes.push(ClassRecord {
                    name: self.ns.prefix_with_ns(&name.name),
                    line: s.span.line,
                    start: s.span.start,
                    early_bound: false,
                    nested: true,
                });
                Ok(())
            }
            StmtKind::Declare { directives, body } => {
                // `zend_compile_declare`: `strict_types` and `encoding` are the
                // file's, settled at compile time (no ops); `ticks` sets
                // `FC(declarables).ticks` for the statement, or for the
                // rest of the file.
                // (Any other directive: "Unsupported declare", the old
                // compiler's warning, and no effect.)
                let orig = self.ticks;
                for d in directives {
                    if d.name.name.eq_ignore_ascii_case(b"ticks") {
                        // (`zval_get_long` of the literal; anything else
                        // is the old compiler's error.)
                        let n = match &d.value.kind {
                            ExprKind::Int(i) => *i,
                            _ => return Err(unsup()),
                        };
                        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                        {
                            self.ticks = n as u32;
                        }
                    }
                }
                match body {
                    Some(b) => {
                        let r = self.compile_stmt(b);
                        self.ticks = orig;
                        r
                    }
                    None => Ok(()),
                }
            }
            // `;` alone, and `?>` closing a statement: nothing.
            StmtKind::Nop => Ok(()),
            StmtKind::Const { consts, attributes } => {
                // `zend_compile_const_decl`: a `ZEND_DECLARE_CONST` per
                // constant, its name a literal and its value a literal or
                // the result of its expression's ops. (The special
                // constants' compile error is the old compiler's.)
                // With attributes it is `ZEND_DECLARE_ATTRIBUTED_CONST`,
                // its `extended_value` the offset of the statement's
                // attributes: how many attributes the file's earlier
                // constants have. (C keeps the attributes of every constant
                // of a file in the main op_array's table, each under the
                // index of its statement's first one: `#[A] const X = 1;
                // #[B, C] const Y = 2;` gives X the offset 0 and Y 1.) The
                // unit's table has one list a statement with attributes, in
                // the file's order. (Their compile errors are the old
                // compiler's.)
                let attrs = if attributes.is_empty() {
                    None
                } else {
                    let offset = self.const_attrs;
                    let count: usize = attributes.iter().map(|g| g.attributes.len()).sum();
                    self.const_attrs = self
                        .const_attrs
                        .saturating_add(u32::try_from(count).unwrap_or(u32::MAX));
                    // One placeholder entry per attributed `const`
                    // statement, in statement order — the old compiler's
                    // `compile_const_stmt` pushes the statement's attribute
                    // list here (stage 3 sources the lists from the AST).
                    self.record.const_attributes.push(Vec::new());
                    Some(offset)
                };
                let declare = if attrs.is_some() {
                    op::DECLARE_ATTRIBUTED_CONST
                } else {
                    op::DECLARE_CONST
                };
                if self.class_lc.is_some() {
                    return Err(unsup());
                }
                for c in consts {
                    let name: &[u8] = &c.name.name;
                    if [&b"true"[..], b"false", b"null"]
                        .iter()
                        .any(|k| name.eq_ignore_ascii_case(k))
                    {
                        return Err(cerr(
                            format!("Cannot redeclare constant '{}'", c.name.as_str_lossy()),
                            c.span.line,
                        ));
                    }
                    let Some(v) = self.eval_const_expr(&c.value) else {
                        // A value that stays a constant expression (C: an
                        // `IS_CONSTANT_AST` literal, which
                        // `ZEND_DECLARE_CONST` evaluates): its ops, then
                        // `ZEND_DECLARE_CONST` of their result. Each op is
                        // on its own node's line, where C reports an error
                        // of the evaluation (`EG(lineno_override)`), and
                        // the declaration on the name's.
                        let first = self.ops.len();
                        // (`zend_const_expr_to_zval`: the value is a
                        // constant expression, with its rules.)
                        let was = std::mem::replace(&mut self.const_expr, true);
                        let n = self.compile_expr(&c.value);
                        self.const_expr = was;
                        let n = n?;
                        #[allow(clippy::cast_possible_truncation)]
                        self.const_expr_ranges
                            .push((first as u32, self.ops.len() as u32));
                        self.line = c.name.span.line;
                        // (A constructor the value calls: its frame's line
                        // is the declaration's, as C's is.)
                        for o in &mut self.ops[first..] {
                            if matches!(
                                o.opcode,
                                op::DO_FCALL | op::DO_FCALL_BY_NAME | op::DO_UCALL | op::DO_ICALL
                            ) {
                                o.lineno = c.name.span.line;
                            }
                        }
                        let full = self.ns.prefix_with_ns(name);
                        let (decl, _) = self.emit_op(
                            declare,
                            Znode::Const(Value::Str(ZStr::from(full))),
                            n,
                            false,
                        );
                        if let Some(offset) = attrs {
                            self.ops[decl].extended_value = offset;
                        }
                        continue;
                    };
                    // (The const element's line: its name's.)
                    self.line = c.name.span.line;
                    // `zend_prefix_with_ns`.
                    let name = self.ns.prefix_with_ns(name);
                    let (decl, _) = self.emit_op(
                        declare,
                        Znode::Const(Value::Str(ZStr::from(name))),
                        Znode::Const(v),
                        false,
                    );
                    if let Some(offset) = attrs {
                        self.ops[decl].extended_value = offset;
                    }
                }
                Ok(())
            }
            StmtKind::InlineHtml(text) => {
                // `T_INLINE_HTML`: `ZEND_AST_ECHO` of the text.
                self.line = s.span.line;
                self.emit_op(
                    op::ECHO,
                    Znode::Const(Value::Str(ZStr::from(&text[..]))),
                    Znode::Unused,
                    false,
                );
                Ok(())
            }
            StmtKind::Switch { subject, cases } => self.compile_switch(subject, cases),
            StmtKind::Break(depth) => self.compile_break_continue(depth.as_ref(), true),
            StmtKind::Continue(depth) => self.compile_break_continue(depth.as_ref(), false),
            StmtKind::Foreach {
                subject,
                key,
                value,
                by_ref,
                body,
            } => self.compile_foreach(subject, key.as_deref(), value, *by_ref, body, s.span.line),
            // (`zend_compile_return`: in a generator the by-reference flag
            // is its yields', not its return's.)
            StmtKind::Return(e) if self.returns_ref && !self.is_generator => {
                // `zend_compile_return` of a function returning by reference:
                // a variable or a call compiled for writing (`BP_VAR_W`, by
                // reference), `ZEND_RETURN_BY_REF` marked for a call
                // (`ZEND_RETURNS_FUNCTION`) or a value (`ZEND_RETURNS_VALUE`).
                let has_finally = self.loop_vars.iter().any(|l| l.opcode == op::FAST_CALL);
                if let Some(re) = e
                    .as_ref()
                    .filter(|e| matches!(e.kind, ExprKind::MethodCall { nullsafe: true, .. }))
                {
                    return Err(cerr(
                        "Cannot take reference of a nullsafe chain",
                        re.span.line,
                    ));
                }
                let is_call = |e: &Expr| {
                    matches!(
                        e.kind,
                        ExprKind::Call { .. }
                            | ExprKind::MethodCall { .. }
                            | ExprKind::StaticCall { .. }
                            | ExprKind::Pipe { .. }
                    )
                };
                let (n, ext) = match e {
                    None => (Znode::Const(Value::Null), 0),
                    Some(e) => match &e.kind {
                        ExprKind::Var(VarName::Name(n)) if is_simple_cv(&n.name) => {
                            // (`zend_compile_var_inner`: the variable's line.)
                            self.line = e.span.line;
                            (Znode::Cv(self.lookup_cv(&n.name)), 0)
                        }
                        // (`zend_compile_var(BP_VAR_W, by_ref = 1)` of a
                        // variable: `$this` and `$$name` not ported; a
                        // nullsafe chain is a compile error.)
                        ExprKind::Dim { .. }
                        | ExprKind::Var(_)
                        | ExprKind::StaticProp { .. }
                        | ExprKind::Prop { .. } => {
                            if matches!(e.kind, ExprKind::Prop { nullsafe: true, .. }) {
                                return Err(cerr(
                                    "Cannot take reference of a nullsafe chain",
                                    e.span.line,
                                ));
                            }
                            match self.compile_send_ref_var(e)? {
                                Some(v) => (v, 0),
                                None => return Err(unsup()),
                            }
                        }
                        _ if is_call(e) => {
                            // The call's result a `VAR` (`BP_VAR_W`), a frameless call's a
                            // `TMP` (C takes the frameless form here, unlike for `=&`).
                            self.func_arg = true;
                            self.send_arg = true;
                            let r = self.compile_expr(e);
                            self.func_arg = false;
                            self.send_arg = false;
                            (r?, ZEND_RETURNS_FUNCTION)
                        }
                        _ => (self.compile_expr(e)?, ZEND_RETURNS_VALUE),
                    },
                };
                let mut n = n;
                // `zend_has_finally`: the reference made now
                // (`ZEND_MAKE_REF` into a `VAR`), so the `finally` code
                // cannot change what is returned.
                if has_finally && matches!(n, Znode::Cv(_) | Znode::Var(_)) {
                    let (at, _) = self.emit_op(op::MAKE_REF, n, Znode::Unused, false);
                    let r = self.get_temporary_variable();
                    (self.ops[at].result_type, self.ops[at].result) = (crate::zend_op::IS_VAR, r);
                    n = Znode::Var(r);
                }
                // (`zend_compile_return` never resets the line: the check
                // and the return are on the one the value's compile left.)
                let line = self.line;
                self.emit_return_type_check(&mut n, e.is_some(), line)?;
                let before_finally = self.ops.len();
                self.handle_loops_and_finally_ex(self.loop_vars.len() + 1, Some(&n), false);
                // "Content of reference might have changed in finally,
                // repeat type check" (when ops were emitted since the
                // last one).
                if before_finally != self.ops.len() && !self.is_generator {
                    self.emit_return_type_check(&mut n, e.is_some(), line)?;
                }
                self.line = line;
                let (at, _) = self.emit_op(op::RETURN_BY_REF, n, Znode::Unused, false);
                self.ops[at].extended_value = ext;
                Ok(())
            }
            StmtKind::Return(e) => {
                // `zend_compile_return`.
                let mut n = match e {
                    Some(e) => self.compile_expr(e)?,
                    None => Znode::Const(Value::Null),
                };
                // `zend_has_finally`: the value copied into a temporary so
                // the `finally` code cannot change it (before the return
                // type check, which then coerces the copy).
                if self.loop_vars.iter().any(|l| l.opcode == op::FAST_CALL)
                    && matches!(n, Znode::Cv(_))
                {
                    n = self.emit_op(op::QM_ASSIGN, n, Znode::Unused, true).1;
                }
                // (`zend_compile_return` never resets the line: the check
                // and the return are on the one the value's compile left,
                // a bare `return;` on the statement's.)
                let line = self.line;
                self.emit_return_type_check(&mut n, e.is_some(), line)?;
                self.handle_loops_and_finally_ex(self.loop_vars.len() + 1, Some(&n), false);
                self.line = line;
                self.emit_op(op::RETURN, n, Znode::Unused, false);
                Ok(())
            }
            // `__halt_compiler();` (`zend_compile_halt_compiler`): no op.
            // The file's `__COMPILER_HALT_OFFSET__` is registered when it
            // is compiled, and nothing after it is code.
            StmtKind::HaltCompiler { .. } => Ok(()),
            _ => Err(unsup_what(&format!("{:?}", s.kind))),
        }
    }

    /// `zend_emit_return_type_check` of a `return` of `n` (`has_expr`: not
    /// a bare `return;`): `ZEND_VERIFY_RETURN_TYPE`, unless the type is
    /// `mixed` or a literal returned is of the type (a literal checked is
    /// copied into a temporary, which `n` then names). (`void` with a value,
    /// `never`, and a bare `return;` of a typed function are compile
    /// errors: not ported.)
    fn emit_return_type_check(&mut self, n: &mut Znode, has_expr: bool, line: u32) -> R<()> {
        let Some(rt) = self.return_type else {
            return Ok(());
        };
        let what = if self.class_lc.is_some() && !self.in_closure {
            "method"
        } else {
            "function"
        };
        if rt.void {
            if has_expr {
                let hint = if matches!(n, Znode::Const(v) if v.is_null()) {
                    " (did you mean \"return;\" instead of \"return null;\"?)"
                } else {
                    ""
                };
                return Err(cerr(
                    format!("A void {what} must not return a value{hint}"),
                    line,
                ));
            }
        } else if rt.never {
            return Err(cerr(
                format!("A never-returning {what} must not return"),
                line,
            ));
        } else if !has_expr {
            let allows_null = rt.mixed || (rt.mask & (1 << php_runtime::ty::NULL)) != 0;
            let hint = if allows_null {
                " (did you mean \"return null;\" instead of \"return;\"?)"
            } else {
                ""
            };
            return Err(cerr(
                format!("A {what} with return type must return a value{hint}"),
                line,
            ));
        } else if !rt.mixed {
            let elide = matches!(&*n, Znode::Const(v) if (rt.mask >> v.ty()) & 1 != 0);
            if !elide {
                self.line = line;
                let was_const = matches!(n, Znode::Const(_));
                let (at, _) = self.emit_op(op::VERIFY_RETURN_TYPE, n.clone(), Znode::Unused, false);
                if was_const {
                    let t = self.get_temporary_variable();
                    (self.ops[at].result_type, self.ops[at].result) = (IS_TMP_VAR, t);
                    *n = Znode::Tmp(t);
                }
            }
        }
        Ok(())
    }

    /// `zend_compile_assign_ref`: the target fetched for writing
    /// (delayed), the source fetched for writing by reference (or a node
    /// compiled already, `zend_emit_assign_ref_znode`), a `ZEND_MAKE_REF` of
    /// a fetched source when the target is not a plain variable (both may
    /// change the same structure, bug #71539), the target's fetches,
    /// `ZEND_ASSIGN_REF` (a property's `ZEND_ASSIGN_OBJ_REF`).
    /// (Static-property targets, `ZEND_ASSIGN_STATIC_PROP_REF`, are not
    /// ported yet.)
    fn compile_assign_ref(&mut self, target: &Expr, src: RefSrc<'_>, line: u32) -> R<Znode> {
        // (A target named by a literal, `ZEND_AST_VAR` of a
        // `ZEND_AST_ZVAL`: no `ZEND_MAKE_REF`.)
        let simple_target = matches!(&target.kind, ExprKind::Var(VarName::Name(_)));
        let mut delayed = Vec::new();
        let t = match &target.kind {
            ExprKind::Var(VarName::Name(n)) if is_simple_cv(&n.name) => {
                Znode::Cv(self.lookup_cv_w(&n.name))
            }
            // An auto global, `$GLOBALS[name]`: fetched for writing
            // by name.
            ExprKind::Var(v) if var_by_name(v) => {
                self.delayed_compile_var_w(target, &mut delayed, FETCH_W)?
            }
            // A static property: its `ZEND_FETCH_STATIC_PROP_W` made the
            // `ZEND_ASSIGN_STATIC_PROP_REF` below.
            ExprKind::StaticProp { .. } => {
                self.delayed_compile_var_w(target, &mut delayed, FETCH_W)?
            }
            ExprKind::Dim { .. } => {
                let t = self.delayed_compile_var_w(target, &mut delayed, FETCH_W)?;
                // `zend_delayed_compile_dim(..., by_ref)` (not
                // `$GLOBALS[name]`'s fetch).
                if let Some(d) = delayed.last_mut().filter(|d| d.opcode == op::FETCH_DIM_W) {
                    d.ext = ZEND_FETCH_DIM_REF;
                }
                t
            }
            // A property (named by an identifier or an expression): its
            // `ZEND_FETCH_OBJ_W` made the `ZEND_ASSIGN_OBJ_REF` below.
            ExprKind::Prop {
                nullsafe: false, ..
            } => self.delayed_compile_var_w(target, &mut delayed, FETCH_W)?,
            _ => return Err(unsup()),
        };
        let value = match src {
            RefSrc::Expr(value) => value,
            // (`zend_emit_assign_ref_znode`: a compiled node, no
            // `ZEND_MAKE_REF`.)
            RefSrc::Node(n) => {
                return self.finish_assign_ref(target, &mut delayed, t, n, false, true, line);
            }
        };
        let v = match &value.kind {
            ExprKind::Var(VarName::Name(n)) if is_simple_cv(&n.name) => {
                Znode::Cv(self.lookup_cv(&n.name))
            }
            // `&$this` (`zend_compile_simple_var` for `BP_VAR_W`:
            // `ZEND_FETCH_THIS` into a `VAR`): the reference is to the
            // fetched value.
            ExprKind::Var(VarName::Name(n)) if &*n.name == b"this" => {
                self.line = value.span.line;
                let (at, _) = self.emit_op(op::FETCH_THIS, Znode::Unused, Znode::Unused, false);
                let r = self.get_temporary_variable();
                (self.ops[at].result_type, self.ops[at].result) = (crate::zend_op::IS_VAR, r);
                Znode::Var(r)
            }
            ExprKind::Var(v) if var_by_name(v) => {
                // `zend_compile_simple_var_no_cv` for `BP_VAR_W`.
                let mut sd = Vec::new();
                let v = self.delayed_compile_var_w(value, &mut sd, FETCH_W)?;
                self.emit_delayed_w(sd);
                v
            }
            ExprKind::Dim { .. }
            | ExprKind::StaticProp { .. }
            | ExprKind::Prop {
                nullsafe: false, ..
            } => {
                // `zend_compile_var(..., BP_VAR_W, by_ref = 1)`.
                let mut sd = Vec::new();
                let v = self.delayed_compile_var_w(value, &mut sd, FETCH_W)?;
                mark_fetch_by_ref(&mut sd);
                self.emit_delayed_w(sd);
                v
            }
            // A call (a pipe is one, `zend_is_call`): its result a `VAR`
            // (`BP_VAR_W`), the op marked `ZEND_RETURNS_FUNCTION`. (A
            // nullsafe chain is a compile error.)
            ExprKind::Call { .. }
            | ExprKind::MethodCall {
                nullsafe: false, ..
            }
            | ExprKind::StaticCall { .. }
            | ExprKind::Pipe { .. } => {
                self.func_arg = true;
                let r = self.compile_expr(value);
                self.func_arg = false;
                match r? {
                    Znode::Var(v) => Znode::Var(v),
                    _ => {
                        return Err(cerr(
                            "Cannot use result of built-in function in write context",
                            value.span.line,
                        ));
                    }
                }
            }
            _ => return Err(unsup()),
        };
        let returns_function = matches!(
            value.kind,
            ExprKind::Call { .. }
                | ExprKind::MethodCall { .. }
                | ExprKind::StaticCall { .. }
                | ExprKind::Pipe { .. }
        );
        self.finish_assign_ref(
            target,
            &mut delayed,
            t,
            v,
            returns_function,
            simple_target,
            line,
        )
    }

    /// The end of [`Self::compile_assign_ref`] once source `v` is compiled:
    /// its `ZEND_MAKE_REF` (not for a plain target, `plain`, nor a compiled
    /// variable), the target's fetches, and the assignment.
    #[allow(clippy::too_many_arguments)]
    fn finish_assign_ref(
        &mut self,
        target: &Expr,
        delayed: &mut Vec<DelayedW>,
        t: Znode,
        v: Znode,
        returns_function: bool,
        plain: bool,
        line: u32,
    ) -> R<Znode> {
        let v = if !plain && !matches!(v, Znode::Cv(_)) {
            self.line = line;
            let (at, _) = self.emit_op(op::MAKE_REF, v, Znode::Unused, false);
            let r = self.get_temporary_variable();
            (self.ops[at].result_type, self.ops[at].result) = (crate::zend_op::IS_VAR, r);
            Znode::Var(r)
        } else {
            v
        };
        self.emit_delayed_w(std::mem::take(delayed));
        if matches!(target.kind, ExprKind::Prop { .. }) {
            // `opline->opcode = ZEND_ASSIGN_OBJ_REF` (its result the
            // fetch's), `zend_emit_op_data(&source_node)`.
            let last = self.ops.len() - 1;
            let o = &mut self.ops[last];
            o.opcode = op::ASSIGN_OBJ_REF;
            o.extended_value &= !ZEND_FETCH_REF;
            if returns_function {
                o.extended_value |= ZEND_RETURNS_FUNCTION;
            }
            self.emit_op(op::OP_DATA, v, Znode::Unused, false);
            return Ok(t);
        }
        if matches!(target.kind, ExprKind::StaticProp { .. }) {
            // `opline->opcode = ZEND_ASSIGN_STATIC_PROP_REF` (its result
            // the fetch's), `zend_emit_op_data(&source_node)`.
            let last = self.ops.len() - 1;
            let o = &mut self.ops[last];
            if o.opcode != op::FETCH_STATIC_PROP_W {
                return Err(unsup());
            }
            o.opcode = op::ASSIGN_STATIC_PROP_REF;
            o.extended_value &= !ZEND_FETCH_REF;
            if returns_function {
                o.extended_value |= ZEND_RETURNS_FUNCTION;
            }
            self.emit_op(op::OP_DATA, v, Znode::Unused, false);
            return Ok(t);
        }
        self.line = line;
        let (at, _) = self.emit_op(op::ASSIGN_REF, t, v, false);
        self.ops[at].extended_value = if returns_function {
            ZEND_RETURNS_FUNCTION
        } else {
            0
        };
        let r = self.get_temporary_variable();
        (self.ops[at].result_type, self.ops[at].result) = (crate::zend_op::IS_VAR, r);
        Ok(Znode::Var(r))
    }

    /// `zend_compile_new` of a named class: `ZEND_NEW` (the name and its
    /// lower case as literals, a cache slot, the argument count), the
    /// arguments sent for an unknown callee, and the constructor's
    /// `ZEND_DO_FCALL`, its result unused. The object is a `VAR`.
    #[allow(clippy::cast_possible_truncation)]
    fn compile_new(
        &mut self,
        class: &php_parser::ast::NewClass,
        args: &php_parser::ast::ArgList,
        line: u32,
    ) -> R<Znode> {
        // `new A(...)`, `new A(?)`: "Cannot create Closure for new
        // expression" (`zend_compile_call_common`), the old compiler's
        // compile error.
        if args.is_partial() {
            return Err(cerr("Cannot create Closure for new expression", line));
        }
        // `zend_compile_class_ref`: a name (a literal), `self`/`parent`/
        // `static` (an unused `op1` holding the fetch type), or an
        // expression (`ZEND_FETCH_CLASS`, its result an `IS_VAR`).
        let (class_node, name_line) = match class {
            php_parser::ast::NewClass::Name(n) => {
                let fetch_type = match n.name.to_ascii_lowercase().as_slice() {
                    _ if n.kind != php_parser::ast::NameKind::Unqualified => 0,
                    b"self" => ZEND_FETCH_CLASS_SELF,
                    b"parent" => ZEND_FETCH_CLASS_PARENT,
                    b"static" => ZEND_FETCH_CLASS_STATIC,
                    _ => 0,
                };
                if fetch_type == 0 {
                    let name = self.plain_class_name(n)?;
                    (Some(name), n.span.line)
                } else {
                    // (In a function outside a class the compile error is
                    // the old compiler's; a file's own code and a constant
                    // expression (`function f($x = new self)`) fetch the
                    // class at run time, `zend_compile_const_expr_new`, and
                    // so does a closure, which may be bound to a class
                    // later: `zend_is_scope_known`.)
                    if self.class_lc.is_none()
                        && fetch_type != ZEND_FETCH_CLASS_STATIC
                        && !self.function_name.is_empty()
                        && !self.in_closure
                        && !self.const_expr
                    {
                        return Err(unsup());
                    }
                    self.new_fetch_type = fetch_type;
                    (None, n.span.line)
                }
            }
            php_parser::ast::NewClass::Expr(e) => {
                match self.compile_class_ref(&php_parser::ast::ClassRef::Expr(e.clone()))? {
                    ClassNode::Name(name) => (Some(name), e.span.line),
                    ClassNode::Fetch(ft) => {
                        self.new_fetch_type = ft;
                        (None, e.span.line)
                    }
                    ClassNode::Var(r2) => {
                        self.new_class_var = Some(r2);
                        (None, e.span.line)
                    }
                }
            }
            // `zend_compile_class_decl` of an anonymous class:
            // `ZEND_DECLARE_ANON_CLASS` (its generated name, its parent's
            // in lower case, a cache slot), its result the `VAR` `NEW`
            // takes. The name comes from the `anon_class` lookup while the
            // unit's declaration table is the source of truth; the merged
            // pass (no lookup) generates it with the old compiler's scheme
            // from its own counter.
            php_parser::ast::NewClass::Anonymous(decl) => {
                let (name, parent) = match self.anon_class.as_ref() {
                    Some(f) => (f.0)(decl.span.start).ok_or_else(|| unsup())?,
                    None => self.anon_class_name(decl)?,
                };
                self.line = decl.span.line;
                let (at, _) = self.emit_op(
                    op::DECLARE_ANON_CLASS,
                    Znode::Const(Value::Str(ZStr::from(name.clone()))),
                    parent.map_or(Znode::Unused, |p| Znode::Const(Value::Str(ZStr::from(p)))),
                    false,
                );
                let r = self.get_temporary_variable();
                let slot = self.alloc_cache_slot();
                let o = &mut self.ops[at];
                o.extended_value = slot;
                (o.result_type, o.result) = (crate::zend_op::IS_VAR, r);
                self.new_class_var = Some(r);
                // The old compiler records the anonymous class as it
                // compiles it (`compile_class_decl`'s `add_class`, then
                // `note_anon_class_start` at its `decl.span.start`): the
                // record here mirrors both, its name the generated one.
                // Skip duplicate record on the second branch of
                // `ZEND_JMP_FRAMELESS` (same `decl.span.start`).
                if !self
                    .record
                    .anon_class_starts
                    .iter()
                    .any(|&(s, _)| s == decl.span.start)
                {
                    self.record.classes.push(ClassRecord {
                        name,
                        line: decl.span.line,
                        start: decl.span.start,
                        early_bound: false,
                        // An anonymous class is never hoisted (it is declared by
                        // its `new class` statement, or linked unbound by
                        // `link_unbound_anon_classes`, neither of which consults
                        // `hoisted_classes`).
                        nested: true,
                    });
                    self.record
                        .anon_class_starts
                        .push((decl.span.start, self.record.classes.len() - 1));
                }
                (None, decl.span.line)
            }
        };
        // `zend_compile_expr_inner` put the line on the `ZEND_AST_NEW`
        // node's, which is its first child's: the class name's, or the
        // anonymous class's (`zend_compile_class_decl` restores it). A class
        // given by an expression leaves the line its compile did.
        if !matches!(class, php_parser::ast::NewClass::Expr(_)) {
            self.line = name_line;
        }
        let name_pos = match class {
            php_parser::ast::NewClass::Name(n) => n.span.start,
            php_parser::ast::NewClass::Expr(e) => e.span.start,
            php_parser::ast::NewClass::Anonymous(d) => d.span.start,
        };
        let is_self = class_node.is_none()
            && self.new_class_var.is_none()
            && self.new_fetch_type == ZEND_FETCH_CLASS_SELF;
        let at = self.get_next_op(op::NEW);
        if let Some(name) = &class_node {
            let lit = self.add_literal(Value::Str(ZStr::from(&name[..])));
            self.add_literal(Value::Str(ZStr::from(name.to_ascii_lowercase())));
            let o = &mut self.ops[at];
            (o.op1_type, o.op1) = (IS_CONST, lit);
        } else if let Some(v) = self.new_class_var.take() {
            let o = &mut self.ops[at];
            (o.op1_type, o.op1) = (crate::zend_op::IS_VAR, v);
        } else {
            let t = std::mem::take(&mut self.new_fetch_type);
            let o = &mut self.ops[at];
            (o.op1_type, o.op1) = (IS_UNUSED, t);
        }
        // (The class a literal names stays while it is declared:
        // `Class::declared_in`.)
        let slot = if class_node.is_some() {
            self.alloc_kept_slots(1)
        } else {
            self.alloc_cache_slot()
        };
        let r = self.get_temporary_variable();
        {
            // (`zend_emit_op_tmp`: the object a `TMP`, GH-20628.)
            let o = &mut self.ops[at];
            o.op2 = slot;
            (o.result_type, o.result) = (IS_TMP_VAR, r);
        }
        let num_args = match self.new_ctor(class_node.as_deref(), name_pos, is_self, args) {
            Some((refs, fbc)) => self.compile_args_known(args, &refs, Some(&fbc))?,
            None => self.compile_args_unknown(args)?,
        };
        self.ops[at].extended_value = num_args;
        // `ZEND_AST_NEW` takes its first child's line: the class name's
        // (`opline->lineno = lineno`: the line being compiled stays the one
        // the arguments left).
        let call = self.get_next_op_at(op::DO_FCALL, name_line);
        let cr = self.get_temporary_variable();
        (self.ops[call].result_type, self.ops[call].result) = (crate::zend_op::IS_VAR, cr);
        self.do_free(&Znode::Var(cr))?;
        Ok(Znode::Tmp(r))
    }

    /// `zend_compile_new`'s constructor known at compile time (`fbc`), its
    /// parameters' pass by reference (the variadic one's past the declared
    /// ones) and the callee as the arguments read it: `ce->constructor` of
    /// the class `CG(class_table)` holds under the literal `name` as the
    /// `new` at `pos` compiles ([`MethodLookup`] of `__construct`:
    /// [`known_ctor`]), else of the class being compiled, named by its own
    /// name or by `self` where the scope is known (`zend_is_scope_known`).
    /// That one is the constructor declared so far (`zend_add_magic_method`
    /// sets it as the declaration begins; the parent's is not inherited
    /// before the class links), whatever its visibility
    /// (`is_func_accessible`: its scope is the active class).
    fn new_ctor(
        &self,
        name: Option<&[u8]>,
        pos: u32,
        is_self: bool,
        args: &php_parser::ast::ArgList,
    ) -> Option<(Vec<bool>, Fbc)> {
        let own = || {
            self.class_methods
                .borrow()
                .iter()
                .find(|m| m.lc == b"__construct")
                .map(|m| (m.ref_params.0.clone(), m.ref_params.1, m.names.clone()))
        };
        let active = self.class_name.as_ref();
        let (mut refs, variadic, names) = match name {
            Some(name) => {
                let lc = name.to_ascii_lowercase();
                match self
                    .method_on_zend
                    .as_ref()
                    .and_then(|f| (f.0)(&lc, b"__construct", pos))
                {
                    Some(m) => (m.by_ref, m.variadic, m.names),
                    None if active.is_some_and(|a| a.as_bytes().eq_ignore_ascii_case(name)) => {
                        own()?
                    }
                    None => return None,
                }
            }
            None if is_self && active.is_some() && self.scope_known() => own()?,
            None => return None,
        };
        let fbc = Fbc::of_method(&refs, Some(variadic), &names);
        if variadic && refs.last() == Some(&true) {
            refs.resize(refs.len().max(args.args.len()), true);
        }
        Some((refs, fbc))
    }

    /// `zend_compile_method_call` with a literal name on an object that is
    /// not `$this`: `ZEND_INIT_METHOD_CALL` (the name and its lower case,
    /// two cache slots), the arguments for an unknown callee,
    /// `ZEND_DO_FCALL` into a temporary.
    #[allow(clippy::cast_possible_truncation)]
    fn compile_method_call(
        &mut self,
        object: &Expr,
        name: &php_parser::ast::MemberName,
        args: &php_parser::ast::ArgList,
        nullsafe: bool,
    ) -> R<Znode> {
        // `zend_short_circuiting_checkpoint()`.
        let checkpoint = self.sc_jumps.len();
        let this = matches!(&object.kind, ExprKind::Var(VarName::Name(n)) if &*n.name == b"this");
        let id = match name {
            php_parser::ast::MemberName::Ident(id) => Some(id),
            // `$o->$m()` / `$o->{expr}()`: the name compiled after the
            // object (`zend_compile_method_call`'s `method_node`); a literal
            // one is as `$o->m()`.
            php_parser::ast::MemberName::Expr(_) => None,
        };
        // (`$this` where it exists, `this_guaranteed_exists`: an unused
        // operand; elsewhere `ZEND_FETCH_THIS`, as any object.)
        let is_this = this;
        let this = this && self.this_ok;
        let obj = if this {
            Znode::Unused
        } else {
            // `zend_short_circuiting_mark_inner(obj_ast)`; `$o?->m()`:
            // `zend_emit_jmp_null` (not for `$this`, which throws when
            // there is none).
            self.sc_inner = !is_this && is_short_circuited_kind(object);
            let obj = match self.compile_expr(object)? {
                // (`"str"->m()`: a literal object operand copied to a
                // temporary, which `ZEND_INIT_METHOD_CALL` reports as C
                // does the literal.)
                n @ Znode::Const(_) => self.emit_op(op::QM_ASSIGN, n, Znode::Unused, true).1,
                n => n,
            };
            if nullsafe && !is_this {
                self.emit_jmp_null(obj.clone(), false);
            }
            obj
        };
        let name_line = match (id, name) {
            (Some(id), _) => id.span.line,
            (None, php_parser::ast::MemberName::Expr(e)) => e.span.line,
            _ => self.line,
        };
        let method = match (id, name) {
            (None, php_parser::ast::MemberName::Expr(e)) => Some(self.compile_expr(e)?),
            _ => None,
        };
        // The method name compiled last: its line.
        self.line = name_line;
        // A constant name (`$o->{'m'}()`): a string, as a literal one.
        let const_name: Option<Vec<u8>> = match &method {
            Some(Znode::Const(v)) => Some(
                v.as_str()
                    .ok_or_else(|| cerr("Method name must be a string", name_line))?
                    .as_bytes()
                    .to_vec(),
            ),
            _ => id.map(|id| id.name.to_vec()),
        };
        let method = if const_name.is_some() { None } else { method };
        let (at, _) = self.emit_op(
            op::INIT_METHOD_CALL,
            obj,
            method.unwrap_or(Znode::Unused),
            false,
        );
        // "Check if this calls a known method on $this": a private or final
        // method of the class declared so far (outside a closure, whose
        // scope may change: `zend_is_scope_known`).
        let mut known = None;
        if let Some(name) = const_name {
            let lc = name.to_ascii_lowercase();
            if this && self.scope_known() && self.class_name.is_some() {
                known = self
                    .class_methods
                    .borrow()
                    .iter()
                    .find(|m| m.lc == lc)
                    .filter(|m| m.bound)
                    .map(|m| (m.on_zend, m.ref_params.clone(), m.names.clone()));
            }
            let lit = self.add_literal(Value::Str(ZStr::from(&name[..])));
            self.add_literal(Value::Str(ZStr::from(lc)));
            let slot = self.alloc_kept_slots(2);
            let o = &mut self.ops[at];
            (o.op2_type, o.op2) = (IS_CONST, lit);
            o.result = slot;
        }
        // A partial application (`zend_compile_call_common` returning true),
        // its arguments sent for the method when it is known (`fbc`,
        // whatever ops its body is on).
        if args.is_partial() {
            // In a nullsafe chain: "Cannot combine nullsafe operator with
            // Closure creation", the old compiler's compile error.
            if self.sc_jumps.len() != checkpoint {
                return Err(unsup());
            }
            let fbc = known
                .map(|(_, (refs, variadic), names)| Fbc::of_method(&refs, Some(variadic), &names));
            return self.compile_call_partial(at, args, fbc.as_ref());
        }
        // `zend_compile_call_common` with the method known: its arguments
        // sent for it, `ZEND_DO_UCALL` (one whose body is on the old ops:
        // sent for any callee, `ZEND_DO_FCALL`).
        let (argc, call_op) = match known {
            Some((true, (mut refs, variadic), names)) => {
                let fbc = Fbc::of_method(&refs, Some(variadic), &names);
                if variadic && refs.last() == Some(&true) {
                    refs.resize(refs.len().max(args.args.len()), true);
                }
                (
                    self.compile_args_known(args, &refs, Some(&fbc))?,
                    op::DO_UCALL,
                )
            }
            _ => (self.compile_args_unknown(args)?, op::DO_FCALL),
        };
        self.ops[at].extended_value = argc;
        // `zend_ast_get_lineno(method_ast)`.
        let call = self.get_next_op_at(call_op, name_line);
        let r = self.get_temporary_variable();
        (self.ops[call].result_type, self.ops[call].result) = (IS_TMP_VAR, r);
        Ok(Znode::Tmp(r))
    }

    /// `zend_compile_call_common` for `BP_VAR_FUNC_ARG` (`func_arg`): the
    /// call op's result left a `VAR` (a special function's or a frameless
    /// call's stays as it is).
    fn call_result_for(&mut self, r: Znode, func_arg: bool) -> Znode {
        if !func_arg {
            return r;
        }
        let Znode::Tmp(t) = r else { return r };
        match self.ops.last_mut() {
            Some(o)
                if o.result_type == IS_TMP_VAR
                    && o.result == t
                    && matches!(
                        o.opcode,
                        op::DO_UCALL | op::DO_ICALL | op::DO_FCALL | op::DO_FCALL_BY_NAME
                    ) =>
            {
                o.result_type = crate::zend_op::IS_VAR;
                Znode::Var(t)
            }
            _ => r,
        }
    }

    /// `zend_compile_parent_property_hook_call`: `parent::$prop::get()` or
    /// `::set()`: `ZEND_INIT_PARENT_PROPERTY_HOOK_CALL` (the property's
    /// name a literal, `op2` the hook's kind), the arguments,
    /// `ZEND_DO_FCALL`. (Its compile errors are the old compiler's.)
    fn compile_parent_hook_call(
        &mut self,
        prop: ZStr,
        set: bool,
        args: &php_parser::ast::ArgList,
        line: u32,
    ) -> R<Znode> {
        let kname = if set { "set" } else { "get" };
        match &self.prop_name {
            None => {
                return Err(cerr(
                    format!(
                        "Must not use parent::${}::{kname}() outside a property hook",
                        prop.to_string_lossy()
                    ),
                    line,
                ));
            }
            Some(hp) if hp.as_bytes() != prop.as_bytes() => {
                return Err(cerr(
                    format!(
                        "Must not use parent::${}::{kname}() in a different property (${})",
                        prop.to_string_lossy(),
                        hp.to_string_lossy()
                    ),
                    line,
                ));
            }
            Some(_) => {
                let cur = self.function_name.to_string_lossy();
                if !cur.ends_with(&format!("::{kname}")) {
                    let other = if set { "get" } else { "set" };
                    return Err(cerr(
                        format!(
                            "Must not use parent::${}::{kname}() in a different property hook ({other})",
                            prop.to_string_lossy()
                        ),
                        line,
                    ));
                }
            }
        }
        if args.is_partial() {
            return Err(cerr(
                "Cannot create Closure for parent property hook call",
                line,
            ));
        }
        let (at, _) = self.emit_op(
            op::INIT_PARENT_PROPERTY_HOOK_CALL,
            Znode::Const(Value::Str(prop)),
            Znode::Unused,
            false,
        );
        self.ops[at].op2 = u32::from(set);
        let argc = self.compile_args_unknown(args)?;
        self.ops[at].extended_value = argc;
        let call = self.get_next_op_at(op::DO_FCALL, line);
        let r = self.get_temporary_variable();
        (self.ops[call].result_type, self.ops[call].result) = (IS_TMP_VAR, r);
        Ok(Znode::Tmp(r))
    }

    /// `zend_compile_static_call` of `$cls::method(...)`: the class fetched
    /// (`zend_compile_class_ref` with `ZEND_FETCH_CLASS_EXCEPTION`: a
    /// `ZEND_FETCH_CLASS` of the expression), `ZEND_INIT_STATIC_METHOD_CALL`
    /// on its `VAR` with the method's name and lower-case name as literals
    /// and two cache slots, the arguments, `ZEND_DO_FCALL`.
    fn compile_dynamic_class_static_call(
        &mut self,
        class: &php_parser::ast::ClassRef,
        method: &[u8],
        args: &php_parser::ast::ArgList,
        line: u32,
    ) -> R<Znode> {
        let mlc = method.to_ascii_lowercase();
        let v = match self.compile_class_ref_chain(class)? {
            ClassNode::Var(v) => v,
            // A constant expression named the class (`(self::class)::m()`,
            // no op emitted): the call of a named class.
            ClassNode::Name(n) => {
                let name = php_parser::ast::Name {
                    kind: php_parser::ast::NameKind::FullyQualified,
                    name: n,
                    span: php_parser::ast::Span {
                        line,
                        ..Default::default()
                    },
                };
                return self.compile_static_call(&name, method, args, line);
            }
            ClassNode::Fetch(t) => {
                let word: &[u8] = match t & 0xf {
                    ZEND_FETCH_CLASS_SELF => b"self",
                    ZEND_FETCH_CLASS_PARENT => b"parent",
                    _ => b"static",
                };
                let name = php_parser::ast::Name {
                    kind: php_parser::ast::NameKind::Unqualified,
                    name: word.to_vec(),
                    span: php_parser::ast::Span {
                        line,
                        ..Default::default()
                    },
                };
                return self.compile_static_call(&name, method, args, line);
            }
        };
        self.line = line;
        let at = self.get_next_op(op::INIT_STATIC_METHOD_CALL);
        // (`zend_is_constructor`: the method operand unused, no cache slot.)
        let (op2, slot) = if mlc == b"__construct" {
            ((IS_UNUSED, 0), 0)
        } else {
            let mlit = self.add_literal(Value::Str(ZStr::from(method)));
            self.add_literal(Value::Str(ZStr::from(mlc)));
            let slot = self.alloc_cache_slot();
            self.alloc_cache_slot();
            ((IS_CONST, mlit), slot)
        };
        {
            let o = &mut self.ops[at];
            (o.op1_type, o.op1) = (crate::zend_op::IS_VAR, v);
            (o.op2_type, o.op2) = op2;
            o.result = slot;
        }
        if args.is_partial() {
            return self.compile_call_partial(at, args, None);
        }
        let argc = self.compile_args_unknown(args)?;
        self.ops[at].extended_value = argc;
        let call = self.get_next_op_at(op::DO_FCALL, line);
        let r = self.get_temporary_variable();
        (self.ops[call].result_type, self.ops[call].result) = (IS_TMP_VAR, r);
        Ok(Znode::Tmp(r))
    }

    /// `zend_compile_static_call` of a method named by an expression
    /// (`Cls::$name()`, `Cls::{expr}()`): the class reference
    /// (`zend_compile_class_ref`), the name compiled, then
    /// `ZEND_INIT_STATIC_METHOD_CALL` with the name as `op2` (a named class
    /// one cache slot, for the class), the arguments for a callee unknown
    /// at compile time, and `ZEND_DO_FCALL`. (A name the expression makes a
    /// literal is not ported.)
    fn compile_static_call_dynamic_name(
        &mut self,
        class: &php_parser::ast::ClassRef,
        method: &Expr,
        args: &php_parser::ast::ArgList,
        line: u32,
    ) -> R<Znode> {
        // `zend_compile_static_call`: a constant name (`A::{'m'}()`) is the
        // method's name, as an identifier is.
        if let ExprKind::String(s) = &method.kind {
            return match class {
                php_parser::ast::ClassRef::Name(n) => self.compile_static_call(n, s, args, line),
                _ => self.compile_dynamic_class_static_call(class, s, args, line),
            };
        }
        let class_node = self.compile_class_ref_chain(class)?;
        let m = self.compile_expr(method)?;
        let mut const_method_str = false;
        let op2 = match m {
            Znode::Cv(v) => (IS_CV, v),
            Znode::Tmp(t) => (IS_TMP_VAR, t),
            Znode::Var(v) => (crate::zend_op::IS_VAR, v),
            Znode::Const(val) => {
                // `zend_compile_static_call`: a constant expression that folds
                // to a string (`A::{'foo' . 'bar'}()`, `A::{__FUNCTION__}()`)
                // compiles as a literal method name (with its lowercase copy
                // and 2 cache slots); a non-string constant (`A::{123}()`,
                // `A::{null}()`) is a compile error.
                let Some(s) = val.as_str().map(|s| s.as_bytes().to_vec()) else {
                    return Err(cerr("Method name must be a string", method.span.line));
                };
                if s.eq_ignore_ascii_case(b"__construct") {
                    (IS_UNUSED, 0)
                } else {
                    let mlit = self.add_literal(Value::Str(ZStr::from(&s[..])));
                    self.add_literal(Value::Str(ZStr::from(s.to_ascii_lowercase())));
                    const_method_str = true;
                    (IS_CONST, mlit)
                }
            }
            _ => return Err(unsup()),
        };
        self.line = line;
        let at = self.get_next_op(op::INIT_STATIC_METHOD_CALL);
        // `zend_set_class_name_op1`.
        let (op1, slot) = match class_node {
            ClassNode::Name(n) => {
                let lit = self.add_literal(Value::Str(ZStr::from(&n[..])));
                self.add_literal(Value::Str(ZStr::from(n.to_ascii_lowercase())));
                let slot = if const_method_str {
                    self.alloc_kept_slots(2)
                } else {
                    self.alloc_cache_slot()
                };
                ((IS_CONST, lit), slot)
            }
            ClassNode::Fetch(t) => {
                let slot = if const_method_str {
                    self.alloc_kept_slots(2)
                } else {
                    0
                };
                ((IS_UNUSED, t | ZEND_FETCH_CLASS_EXCEPTION), slot)
            }
            ClassNode::Var(v) => {
                let slot = if const_method_str {
                    let s = self.alloc_cache_slot();
                    self.alloc_cache_slot();
                    s
                } else {
                    0
                };
                ((crate::zend_op::IS_VAR, v), slot)
            }
        };
        {
            let o = &mut self.ops[at];
            (o.op1_type, o.op1) = op1;
            (o.op2_type, o.op2) = op2;
            o.result = slot;
        }
        if args.is_partial() {
            return self.compile_call_partial(at, args, None);
        }
        let argc = self.compile_args_unknown(args)?;
        self.ops[at].extended_value = argc;
        let call = self.get_next_op_at(op::DO_FCALL, line);
        let r = self.get_temporary_variable();
        (self.ops[call].result_type, self.ops[call].result) = (IS_TMP_VAR, r);
        Ok(Znode::Tmp(r))
    }

    /// `zend_compile_static_call` of a named class's method by a literal
    /// name, outside a class: `ZEND_INIT_STATIC_METHOD_CALL` (the class's
    /// and the method's names with their lower case, two cache slots); a
    /// user class's method on C's ops bound at compile time (the sends for a
    /// known callee, `ZEND_DO_UCALL`), a class declared at run time unknown
    /// (`ZEND_DO_FCALL`). (An internal class's method, known at compile
    /// time, is not ported yet.)
    #[allow(clippy::cast_possible_truncation)]
    fn compile_static_call(
        &mut self,
        n: &php_parser::ast::Name,
        method: &[u8],
        args: &php_parser::ast::ArgList,
        line: u32,
    ) -> R<Znode> {
        let mlc = method.to_ascii_lowercase();
        let partial = args.is_partial();
        // `zend_is_constructor`: the method operand unused (the call runs
        // `ce->constructor`), never bound at compile time.
        let ctor = mlc == b"__construct";
        // `self::`, `parent::`, `static::` (`zend_compile_class_ref`: an
        // unused `op1` holding the fetch type and
        // `ZEND_FETCH_CLASS_EXCEPTION`).
        let ft = if n.kind == php_parser::ast::NameKind::Unqualified {
            if n.name.eq_ignore_ascii_case(b"self") {
                Some(ZEND_FETCH_CLASS_SELF)
            } else if n.name.eq_ignore_ascii_case(b"parent") {
                Some(ZEND_FETCH_CLASS_PARENT)
            } else if n.name.eq_ignore_ascii_case(b"static") {
                Some(ZEND_FETCH_CLASS_STATIC)
            } else {
                None
            }
        } else {
            None
        };
        // (`zend_is_scope_known`: not in a file's own code.)
        if ft.is_some()
            && self.class_lc.is_none()
            && !self.in_closure
            && !self.function_name.is_empty()
            && !self.const_expr
        {
            return Err(unsup());
        }
        // "Check if we already know which method we're calling": a method of
        // the class being compiled, declared so far (`self::`, or its own
        // name, where the scope is known); a user class's of the file
        // (`ZEND_COMPILE_IGNORE_OTHER_FILES`) on C's ops. (One on the old
        // ops, or an internal class's, is resolved when the call runs: the
        // same call, `ZEND_DO_FCALL`.)
        let own = !ctor
            && self.scope_known()
            && self.class_name.is_some()
            && (ft == Some(ZEND_FETCH_CLASS_SELF)
                || (ft.is_none() && self.refers_to_active_class(n)));
        let mut known = if own {
            self.class_methods
                .borrow()
                .iter()
                .find(|m| m.lc == mlc)
                .filter(|m| m.on_zend)
                .map(|m| {
                    let (mut refs, variadic) = m.ref_params.clone();
                    let fbc = Fbc::of_method(&refs, Some(variadic), &m.names);
                    if variadic && refs.last() == Some(&true) {
                        refs.resize(refs.len().max(args.args.len()), true);
                    }
                    (refs, fbc)
                })
        } else {
            None
        };
        let class = match ft {
            Some(ft) => None.ok_or(ft),
            None => Ok(self.plain_class_name(n)?),
        };
        // A class `CG(class_table)` holds as the call compiles: one of the
        // file's the declaration bound before it, an internal one, or
        // (without opcache, `ZEND_COMPILE_IGNORE_OTHER_FILES`) another
        // file's ([`MethodLookup`]).
        let mut internal_callee = false;
        if let Ok(name) = &class {
            if known.is_none() && !own && !ctor {
                let lc = name.to_ascii_lowercase();
                if let Some(m) = self
                    .method_on_zend
                    .as_ref()
                    .and_then(|f| (f.0)(&lc, &mlc, n.span.start))
                {
                    // `ARG_SHOULD_BE_SENT_BY_REF` past the declared
                    // parameters: the variadic one's.
                    let fbc = Fbc::of_method(&m.by_ref, Some(m.variadic), &m.names);
                    let mut refs = m.by_ref;
                    if m.variadic && refs.last() == Some(&true) {
                        refs.resize(refs.len().max(args.args.len()), true);
                    }
                    internal_callee = m.internal;
                    known = Some((refs, fbc));
                }
            }
        }
        // A partial application's callee as `zend_get_compatible_func_or_null`
        // knows it: a method the class being compiled has declared so far
        // (whatever ops its body is on), or another class's of the file on
        // C's ops (whether its last parameter is variadic not known here).
        let pfa_fbc = match (partial, own) {
            (false, _) => None,
            (true, true) => self
                .class_methods
                .borrow()
                .iter()
                .find(|m| m.lc == mlc)
                .map(|m| Fbc::of_method(&m.ref_params.0, Some(m.ref_params.1), &m.names)),
            (true, false) => known.as_ref().map(|(r, _)| Fbc::of_method(r, None, &[])),
        };
        self.line = line;
        let at = self.get_next_op(op::INIT_STATIC_METHOD_CALL);
        let op1 = match &class {
            Err(ft) => (IS_UNUSED, ft | ZEND_FETCH_CLASS_EXCEPTION),
            Ok(name) => {
                let lit = self.add_literal(Value::Str(ZStr::from(&name[..])));
                self.add_literal(Value::Str(ZStr::from(name.to_ascii_lowercase())));
                (IS_CONST, lit)
            }
        };
        let (op2, slot) = if ctor {
            // (One cache slot, for the class, when it is named.)
            let slot = if op1.0 == IS_CONST {
                self.alloc_cache_slot()
            } else {
                0
            };
            ((IS_UNUSED, 0), slot)
        } else {
            let mlit = self.add_literal(Value::Str(ZStr::from(method)));
            self.add_literal(Value::Str(ZStr::from(mlc)));
            let slot = self.alloc_kept_slots(2);
            ((IS_CONST, mlit), slot)
        };
        {
            let o = &mut self.ops[at];
            (o.op1_type, o.op1) = op1;
            (o.op2_type, o.op2) = op2;
            o.result = slot;
        }
        if partial {
            return self.compile_call_partial(at, args, pfa_fbc.as_ref());
        }
        let num_args = if let Some((ref_params, fbc)) = &known {
            self.compile_args_known(args, ref_params, Some(fbc))?
        } else {
            self.compile_args_unknown(args)?
        };
        self.ops[at].extended_value = num_args;
        let call = self.get_next_op_at(
            if known.is_some() && !internal_callee {
                op::DO_UCALL
            } else {
                op::DO_FCALL
            },
            line,
        );
        let r = self.get_temporary_variable();
        (self.ops[call].result_type, self.ops[call].result) = (IS_TMP_VAR, r);
        Ok(Znode::Tmp(r))
    }

    /// `zend_compile_call_common` of a partial application (`f(?, 1)`,
    /// `$o->m(a: ?, ...)`: arguments of kind `ZEND_AST_CALLABLE_CONVERT`
    /// that are not a first-class callable's), the call's `INIT` op at
    /// `init`, the callee `fbc` when it is known at compile time: the
    /// arguments ([`Self::compile_args_partial`]), then
    /// `zend_compile_call_partial`: the `INIT` op given the argument count
    /// (`ZEND_INIT_FCALL` also its frame's size, `zend_vm_calc_used_stack`)
    /// and `ZEND_CALLABLE_CONVERT_PARTIAL` where the call's op would be,
    /// its result a temporary: `op1` the closure's name
    /// ([`Self::partial_name`]), `op2` the `named_positions` array, or
    /// unused without one, `extended_value` the offset of two cache slots, with
    /// [`ZEND_PARTIAL_USES_VARIADIC_PLACEHOLDER`] for `...`. No
    /// `ZEND_CHECK_UNDEF_ARGS`, no `ZEND_EXT_FCALL_BEGIN`/`_END`.
    ///
    /// In a constant expression a static method's call is marked
    /// [`CONST_EXPR_FCC`] (OR'ed with the count), as a first-class
    /// callable's is: the executor resolves the method as
    /// `zend_ast_evaluate` does.
    fn compile_call_partial(
        &mut self,
        init: usize,
        args: &php_parser::ast::ArgList,
        fbc: Option<&Fbc>,
    ) -> R<Znode> {
        use php_parser::ast::ArgKind;
        // `zend_compile_call_common`.
        self.ops[init].extended_value = 0;
        // ("Cannot create Closure for new expression": the old compiler's
        // compile error.)
        if self.ops[init].opcode == op::NEW {
            return Err(unsup());
        }
        let pa = self.compile_args_partial(args, fbc)?;
        // `zend_compile_call_partial`.
        let init_op = &mut self.ops[init];
        init_op.extended_value = pa.arg_count;
        if init_op.opcode == op::INIT_FCALL {
            // (Emitted for a callee known at compile time only.)
            let Some(callee) = fbc else {
                return Err(unsup());
            };
            init_op.op1 = callee.used_stack(pa.arg_count);
        }
        if self.const_expr
            && init_op.opcode == op::INIT_STATIC_METHOD_CALL
            && init_op.op2_type == IS_CONST
            && init_op.op1_type != crate::zend_op::IS_VAR
        {
            init_op.extended_value |= CONST_EXPR_FCC;
        }
        let (at, result) = self.emit_op(
            op::CALLABLE_CONVERT_PARTIAL,
            Znode::Unused,
            Znode::Unused,
            true,
        );
        // `zend_alloc_cache_slots(2)`.
        let slot = self.alloc_cache_slot();
        self.alloc_cache_slot();
        // The name's line: the op's (`opline->lineno`); in a constant
        // expression the `ZEND_AST_CALLABLE_CONVERT` node's, made where the
        // first placeholder made the arguments one
        // (`zend_compile_const_expr_fcc`'s `fcc->lineno`).
        let line = if self.const_expr {
            args.args
                .iter()
                .find(|arg| {
                    matches!(
                        arg.kind,
                        ArgKind::Placeholder
                            | ArgKind::VariadicPlaceholder
                            | ArgKind::NamedPlaceholder(_)
                    )
                })
                .map_or(self.ops[at].lineno, |arg| arg.span.line)
        } else {
            self.ops[at].lineno
        };
        let name = self.partial_name(line);
        let name = self.add_literal(Value::Str(name));
        // `const_args`, after the name: opcache's optimizer sets it when the
        // file is compiled ([`crate::pfa_const_args`]), but not where a
        // constant expression is evaluated.
        self.add_literal(if self.const_expr {
            Value::Null
        } else {
            Value::Int(0)
        });
        crate::pfa_const_args::note_partial();
        let named = pa
            .named_positions
            .map(|table| self.add_literal(Value::Array(php_runtime::ZArray::from_table(table))));
        let conv = &mut self.ops[at];
        conv.extended_value = slot;
        if pa.uses_variadic_placeholder {
            conv.extended_value |= ZEND_PARTIAL_USES_VARIADIC_PLACEHOLDER;
        }
        (conv.op1_type, conv.op1) = (IS_CONST, name);
        if let Some(named) = named {
            (conv.op2_type, conv.op2) = (IS_CONST, named);
        }
        Ok(result)
    }

    /// `zend_compile_args_ex` with `is_call_partial`: the arguments of a
    /// partial application. A placeholder is `ZEND_SEND_PLACEHOLDER`, by
    /// position (`op2` its number, `result` its slot, `EX_NUM_TO_VAR`) or by
    /// name (`op2` the name, `result` two cache slots; the name added to
    /// `named_positions` with its ordinal among the named placeholders);
    /// `...` emits nothing (the conversion's flag). A bound argument is sent
    /// as a call's: to the parameter the callee declares when it is known
    /// ([`Self::compile_send_known`]), else as to a callee unknown at
    /// compile time ([`Self::compile_send_unknown`]). A named argument or
    /// placeholder that is the known callee's next parameter, none left
    /// undefined before it, is sent by position ("using named arguments,
    /// but passing in order"), and is not in `named_positions`. No
    /// `ZEND_CHECK_UNDEF_ARGS` follows.
    ///
    /// The compile errors (argument unpacking, a positional argument after
    /// a named one, `...` not last or given twice) are the old compiler's.
    #[allow(clippy::cast_possible_truncation)]
    fn compile_args_partial(
        &mut self,
        args: &php_parser::ast::ArgList,
        fbc: Option<&Fbc>,
    ) -> R<PartialArgs> {
        use php_parser::ast::ArgKind;
        let mut uses_named_args = false;
        // Whether arguments may be left undefined (by named ones).
        let mut may_have_undef = false;
        let mut uses_variadic_placeholder = false;
        let mut arg_count = 0u32;
        let mut named_positions: Option<php_runtime::HashTable> = None;
        for (i, arg) in args.args.iter().enumerate() {
            // `arg_num` (`None`: `(uint32_t) -1`) and `arg_name`.
            let mut arg_num = Some(i as u32 + 1);
            let mut arg_name: Option<ZStr> = None;
            // The name written, and the value sent (`None`: a placeholder).
            let (name, value) = match &arg.kind {
                // "Cannot use argument unpacking after named arguments",
                // "Cannot combine partial application and unpacking".
                ArgKind::Unpack(_) => return Err(unsup()),
                ArgKind::Named { name, value } => (Some(&name.name[..]), Some(value)),
                ArgKind::NamedPlaceholder(name) => (Some(&name.name[..]), None),
                ArgKind::Positional(value) => (None, Some(value)),
                ArgKind::Placeholder | ArgKind::VariadicPlaceholder => (None, None),
            };
            if let Some(name) = name {
                uses_named_args = true;
                let name = ZStr::from(name);
                match fbc.and_then(|callee| callee.arg_num(name.as_bytes())) {
                    // Using named arguments, but passing in order.
                    Some(Some(num)) if num == arg_count + 1 && !may_have_undef => {
                        arg_num = Some(num);
                        arg_count += 1;
                    }
                    Some(num) => {
                        arg_num = num;
                        may_have_undef = true;
                        arg_name = Some(name);
                    }
                    // (No callee known, or not its parameters' names.)
                    None => {
                        arg_num = None;
                        may_have_undef = true;
                        arg_name = Some(name);
                    }
                }
                if uses_variadic_placeholder {
                    return Err(cerr("Variadic placeholder must be last", arg.span.line));
                }
            } else {
                let variadic = arg.kind == ArgKind::VariadicPlaceholder;
                // ("Cannot use positional argument after named argument".)
                if uses_named_args && !variadic {
                    return Err(unsup());
                }
                // ("Variadic placeholder may only appear once", "Variadic
                // placeholder must be last".)
                if uses_variadic_placeholder {
                    return Err(unsup());
                }
                // `...`: no op, the conversion's
                // `ZEND_PARTIAL_USES_VARIADIC_PLACEHOLDER`.
                if variadic {
                    uses_variadic_placeholder = true;
                    continue;
                }
                arg_count += 1;
            }
            // The argument's slot (from 0) when it is sent by position (one
            // sent by name has none: wrapping, never read).
            let slot = arg_num.unwrap_or(arg_count).wrapping_sub(1) as usize;
            let Some(expr) = value else {
                // `ZEND_SEND_PLACEHOLDER` (`zend_hash_add`: a name given
                // twice keeps its first ordinal).
                if let Some(name) = &arg_name {
                    let table = named_positions.get_or_insert_with(php_runtime::HashTable::new);
                    let ordinal = i64::try_from(table.len()).unwrap_or(i64::MAX);
                    table.add(
                        php_runtime::ArrayKey::Str(name.clone()),
                        Value::Int(ordinal),
                    );
                }
                let (at, _) =
                    self.emit_op(op::SEND_PLACEHOLDER, Znode::Unused, Znode::Unused, false);
                self.set_send_target(at, arg_name.as_ref(), slot, true);
                continue;
            };
            // A bound argument: sent to the parameter the callee declares
            // (`fbc && arg_num != (uint32_t) -1`), else as to a callee
            // unknown at compile time.
            match fbc
                .zip(arg_num)
                .and_then(|(callee, num)| callee.send_mode(num))
            {
                Some((by_ref, prefer)) => {
                    // The first op the argument's own compilation emits (the
                    // inner call's, when it is a call): what the inlining below
                    // removes.
                    let pre = self.ops.len();
                    let (opcode, node) = self.compile_send_known(expr, by_ref, prefer)?;
                    let (at, _) = self.emit_op(opcode, node, Znode::Unused, false);
                    self.set_send_target(at, arg_name.as_ref(), slot, true);
                    // A call whose result is a literal and whose parameters
                    // all have defaults may be replaced by that value
                    // (`PFA 4/n`, `zend_try_inline_call`, run when the partial
                    // application is optimized); see the method for when. Only
                    // with the call-graph pass on (`PFA_CONST_ARGS`), whose
                    // `const_args` it is for ([`crate::pfa_const_args`]).
                    if PFA_CONST_ARGS.with(std::cell::Cell::get) {
                        if let ExprKind::Call { callee, args } = &expr.kind {
                            if !by_ref && !args.is_partial() {
                                if let Some(lit) = self.pfa_inline_literal(callee, args) {
                                    let l = self.add_literal(lit);
                                    self.ops[at].op1 = l;
                                    self.ops[at].op1_type = IS_CONST;
                                    // The inner call's ops (its `INIT_FCALL`,
                                    // its arguments' sends and its `DO_UCALL`)
                                    // are now dead: the send carries the literal
                                    // instead. They are removed whole — sound
                                    // because [`Self::pfa_inline_literal`]
                                    // requires every argument of the call to be
                                    // a literal, so none has a side effect to
                                    // keep (C's
                                    // `zend_delete_call_instructions` walks them
                                    // back one by one, keeping nested calls).
                                    // The rewritten send is left as the last op
                                    // for the `const_args` check below.
                                    self.ops.drain(pre..at);
                                }
                            }
                        }
                    }
                }
                None => {
                    self.compile_send_unknown(expr, arg_name.as_ref(), slot, arg_list_line(args))?;
                }
            }
        }
        Ok(PartialArgs {
            arg_count,
            uses_variadic_placeholder,
            named_positions,
        })
    }

    /// `zend_try_inline_call`'s answer for a bound argument's call, as a
    /// value to send instead of calling it (`PFA 4/n`: a call whose body is
    /// `return <literal>;` and whose parameters the call satisfies has its
    /// call replaced by that literal when the partial application is
    /// optimized, so its value is no lexical variable of the partial's).
    /// The literal, or `None` when the callee is not one of those: a method
    /// or an internal function, a call sending fewer arguments than the
    /// callee requires, a `#[\Deprecated]` or type-hinted or by-ref-parameter
    /// callee, an argument that is not a literal, or a parameter a call does
    /// not send whose default is not a literal. (The callee is found by name
    /// the way a call resolves it — the resolved name is looked up in the
    /// file's top-level user functions, case-insensitively; a name that
    /// resolves to a function not in that table simply misses, a missed
    /// optimization never a wrong value.)
    fn pfa_inline_literal(
        &self,
        callee: &php_parser::ast::Callee,
        args: &php_parser::ast::ArgList,
    ) -> Option<Value> {
        use php_parser::ast::{ArgKind, Callee};
        let Callee::Name(name) = callee else {
            return None;
        };
        let (resolved, _fully_qualified) = self.ns.resolve_function_name(name);
        // The registry holds the file's top-level user functions, in
        // declaration order, under their lower-case name; the call looks its
        // callee up by the resolved name, case-insensitively (as a call does
        // at run time).
        let lc = resolved.to_ascii_lowercase();
        let f = &self
            .functions
            .iter()
            .find(|(n, _)| n.as_bytes() == lc.as_slice())?
            .1;
        // `zend_try_inline_call`'s eligibility (optimize_func_calls.c:83-108):
        // a user function without parameter type hints or `#[\Deprecated]`
        // (`param_type_hints`, `deprecated`), and no by-reference parameter —
        // the by-ref check spans the variadic slot too, which `ref_params`
        // covers. (`#[\NoDiscard]` is not excluded: this hook always uses the
        // result, and C drops `ZEND_ACC_NODISCARD` from its check only when
        // the result is unused.) A variadic callee is not excluded here: its
        // `RECV_VARIADIC` sits at `ops[num_args]`, so the return check below
        // rejects it.
        if f.param_type_hints || f.deprecated || f.ref_params.iter().any(|&r| r) {
            return None;
        }
        // Every argument of the call is a literal sent by position (a named or
        // placeholder argument, or one that is not a literal, is not
        // inlinable: the ops drained below must have no side effect). `sent`
        // is the number of arguments the call sends.
        let mut sent = 0usize;
        for a in &args.args {
            let ArgKind::Positional(e) = &a.kind else {
                return None;
            };
            if literal_default(e).is_none() {
                return None;
            }
            sent += 1;
        }
        // The call must send at least `required_num_args` arguments (C:87, a
        // lower bound only — extra arguments are fine).
        if (sent as u32) < f.required_num_args {
            return None;
        }
        // The body is `return <literal>;`: the op right after the receives
        // (`opcodes[num_args]`, C:88) is a `RETURN` of a constant (C:92). (A
        // declared return type's `VERIFY_RETURN_TYPE`, or a generator's
        // `GENERATOR_CREATE`, sits there instead and fails the check.)
        let ret = f.ops.get(f.num_args as usize)?;
        if ret.opcode != op::RETURN || ret.op1_type != IS_CONST {
            return None;
        }
        // A parameter the call does not send must have a literal default: its
        // `RECV_INIT`'s op2 a constant (C:110-119 rejects an `IS_CONSTANT_AST`
        // default, which here is an unused op2 — only a literal default
        // compiles to a constant op2).
        if sent < f.num_args as usize {
            for o in &f.ops[sent..f.num_args as usize] {
                if o.opcode != op::RECV_INIT || o.op2_type != IS_CONST {
                    return None;
                }
            }
        }
        let lit = f.literals.get(ret.op1 as usize)?;
        Some(lit.clone())
    }

    /// `zend_compile_partial_name`: the name of a partial application's
    /// closure, `{closure:pfa:<where>:<line>}` (as GH-13550 names closures;
    /// not unique), after the op array it is declared in: a method's
    /// `Class::name()`, a function's `name()`, a closure's own name, or the
    /// file of a script's own code. A constant expression compiled as an op
    /// array of its own ([`Self::compile_const_expr`]) is named after the op
    /// array C compiles it in (`CG(active_op_array)`), whose name and
    /// `__METHOD__` are `function_const` and `method_const`. (A class
    /// declared inside a method: its constant expressions' are named after
    /// the method without its class, which neither names.)
    fn partial_name(&self, line: u32) -> ZStr {
        let mut out = b"{closure:pfa:".to_vec();
        let (function, closure) = match &self.function_const {
            // (A closure's name is `{closure:...}`, no function's can be.)
            Some(func) => (func, func.as_bytes().starts_with(b"{closure")),
            None => (&self.function_name, self.in_closure),
        };
        if function.is_empty() {
            // The script's own code: its file.
            if let Some(file) = &self.filename {
                out.extend_from_slice(file.as_bytes());
            }
        } else if closure {
            // A closure: its name, without class or parentheses.
            out.extend_from_slice(function.as_bytes());
        } else {
            let method = self
                .method_const
                .as_ref()
                .filter(|method| !method.is_empty());
            match (&self.function_const, method, &self.class_name) {
                // `__METHOD__` where the expression is compiled: `Class::name`
                // in a method, the name in a function.
                (Some(_), Some(method), _) => out.extend_from_slice(method.as_bytes()),
                (None, _, Some(class)) => {
                    out.extend_from_slice(class.as_bytes());
                    out.extend_from_slice(b"::");
                    out.extend_from_slice(function.as_bytes());
                }
                _ => out.extend_from_slice(function.as_bytes()),
            }
            out.extend_from_slice(b"()");
        }
        out.push(b':');
        out.extend_from_slice(line.to_string().as_bytes());
        out.push(b'}');
        ZStr::from(out)
    }

    /// `zend_compile_args` for a callee known at compile time: each
    /// positional argument sent by value (`SEND_VAR`/`SEND_VAL`), or, to a
    /// parameter taken by reference, a variable by `SEND_REF`.
    /// Named or unpacked arguments are [`Self::compile_args_fbc`]'s, with
    /// the callee's parameters (`fbc`; without it, as for a callee not
    /// known at compile time).
    #[allow(clippy::cast_possible_truncation)]
    fn compile_args_known(
        &mut self,
        args: &php_parser::ast::ArgList,
        ref_params: &[bool],
        fbc: Option<&Fbc>,
    ) -> R<u32> {
        use php_parser::ast::ArgKind;
        if args
            .args
            .iter()
            .any(|a| !matches!(a.kind, ArgKind::Positional(_)))
        {
            return match fbc {
                Some(fbc) => self.compile_args_fbc(args, fbc),
                None => self.compile_args_unknown(args),
            };
        }
        for (i, a) in args.args.iter().enumerate() {
            let ArgKind::Positional(e) = &a.kind else {
                return Err(unsup());
            };
            // `zend_compile_args` with the callee known: a variable to a
            // parameter taken by reference `ZEND_SEND_REF` (it fetched for
            // writing); anything else to one is not ported yet.
            if ref_params.get(i).copied().unwrap_or(false) {
                if let Some((opcode, n)) = self.compile_call_arg_to_ref(e, true)? {
                    let (at, _) = self.emit_op(opcode, n, Znode::Unused, false);
                    let o = &mut self.ops[at];
                    o.op2 = i as u32 + 1;
                    o.result = ex_num_to_var(i as u32);
                    continue;
                }
                let (opcode, n) = match self.compile_send_ref_var(e)? {
                    Some(n) => (op::SEND_REF, n),
                    None => self.compile_other_arg_to_ref(e, true)?,
                };
                let (at, _) = self.emit_op(opcode, n, Znode::Unused, false);
                let o = &mut self.ops[at];
                o.op2 = i as u32 + 1;
                o.result = ex_num_to_var(i as u32);
                continue;
            }
            let n = self.compile_expr(e)?;
            // `zend_compile_args`: by value to a known function: a variable
            // or a call's result `SEND_VAR`. (A `VAR`, `new`'s object,
            // `ZEND_SEND_VAR` as well.)
            let opcode = if matches!(n, Znode::Cv(_) | Znode::Var(_)) {
                op::SEND_VAR
            } else {
                op::SEND_VAL
            };
            let (at, _) = self.emit_op(opcode, n, Znode::Unused, false);
            let o = &mut self.ops[at];
            o.op2 = i as u32 + 1;
            o.result = ex_num_to_var(i as u32);
        }
        Ok(args.args.len() as u32)
    }

    /// `zend_compile_func_array_slice`: in a function,
    /// `array_slice(func_get_args(), n)` (the name resolved as a call's is,
    /// no arguments; `n` an integer literal not below 0) is
    /// `ZEND_FUNC_GET_ARGS` from argument `n`. `None`: not that pattern.
    fn compile_func_array_slice(&mut self, args: &php_parser::ast::ArgList) -> Option<Znode> {
        use php_parser::ast::{ArgKind, Callee};
        if self.function_name.is_empty() {
            return None;
        }
        let [a, b] = args.args.as_slice() else {
            return None;
        };
        let (ArgKind::Positional(call), ArgKind::Positional(first)) = (&a.kind, &b.kind) else {
            return None;
        };
        let (
            ExprKind::Call {
                callee,
                args: inner,
            },
            ExprKind::Int(skip),
        ) = (&call.kind, &first.kind)
        else {
            return None;
        };
        let Callee::Name(name) = &**callee else {
            return None;
        };
        let (resolved, _) = self.ns.resolve_function_name(name);
        if !resolved.eq_ignore_ascii_case(b"func_get_args") || !inner.args.is_empty() || *skip < 0 {
            return None;
        }
        Some(
            self.emit_op(
                op::FUNC_GET_ARGS,
                Znode::Const(Value::Int(*skip)),
                Znode::Unused,
                true,
            )
            .1,
        )
    }

    /// `zend_compile_args` of a call's result or `$GLOBALS` sent to a
    /// parameter a callee known at compile time takes by reference (`must`:
    /// not just `PREFER_REF`): the call compiled for `BP_VAR_FUNC_ARG` (its
    /// result a `VAR`) and sent by `ZEND_SEND_VAR_NO_REF` (the notice "Only
    /// variables should be passed by reference" for a value), by
    /// `ZEND_SEND_VAL` to a `PREFER_REF` one; a temporary (a call made a
    /// builtin's op, `$GLOBALS`'s copy) by `ZEND_SEND_VAL_EX` (the error
    /// when it must be a reference) or `ZEND_SEND_VAL`. `None`, nothing
    /// emitted, for any other argument.
    fn compile_call_arg_to_ref(&mut self, e: &Expr, must: bool) -> R<Option<(u8, Znode)>> {
        let call = matches!(
            e.kind,
            ExprKind::Call { .. }
                | ExprKind::Pipe { .. }
                | ExprKind::MethodCall {
                    nullsafe: false,
                    ..
                }
                | ExprKind::StaticCall { .. }
        );
        if !call && !is_globals_fetch(e) {
            return Ok(None);
        }
        self.func_arg = call;
        let n = self.compile_expr(e);
        self.func_arg = false;
        let n = n?;
        let opcode = match (&n, must) {
            (Znode::Var(_), true) => op::SEND_VAR_NO_REF,
            (Znode::Var(_), false) => op::SEND_VAL,
            (Znode::Cv(_), _) => return Err(unsup()),
            (_, true) => op::SEND_VAL_EX,
            (_, false) => op::SEND_VAL,
        };
        Ok(Some((opcode, n)))
    }

    /// `zend_compile_args` of an argument to a parameter a callee known at
    /// compile time takes by reference, that is neither a variable
    /// [`Self::compile_send_ref_var`] fetches nor a call: a static property
    /// fetched for writing (`ZEND_SEND_REF`); any other expression its
    /// value, a `VAR` by `ZEND_SEND_VAR_NO_REF` (the notice), a temporary
    /// by `ZEND_SEND_VAL_EX` (the `Error` at run time: it "could not be
    /// passed by reference"), `ZEND_SEND_VAL` to a `PREFER_REF` parameter
    /// (`must` false) and for `$this`.
    fn compile_other_arg_to_ref(&mut self, e: &Expr, must: bool) -> R<(u8, Znode)> {
        if let ExprKind::StaticProp { .. } = &e.kind {
            let mut d = Vec::new();
            let v = self.delayed_compile_var_w(e, &mut d, FETCH_W)?;
            self.emit_delayed_w(d);
            return Ok((op::SEND_REF, v));
        }
        let this = matches!(&e.kind, ExprKind::Var(VarName::Name(n)) if &*n.name == b"this");
        let n = self.compile_expr(e)?;
        let opcode = match (&n, must && !this) {
            (Znode::Var(_), true) => op::SEND_VAR_NO_REF,
            (Znode::Cv(_), _) => return Err(unsup()),
            (_, true) => op::SEND_VAL_EX,
            (_, false) => op::SEND_VAL,
        };
        Ok((opcode, n))
    }

    /// `zend_compile_var(.., BP_VAR_W, by_ref = 1)` of an argument a callee
    /// known at compile time takes by reference (`zend_is_passable_by_ref`),
    /// for `ZEND_SEND_REF`: a compiled variable as it is; an auto global or
    /// `$GLOBALS[name]` fetched by name; an element or a property fetched
    /// for writing, the last fetch marked by reference; `$this` its
    /// `ZEND_FETCH_THIS`, an `IS_VAR` (`zend_compile_simple_var`); an
    /// assignment by reference its `VAR`, not dereferenced. `None`, nothing
    /// emitted, for anything else (a call's result, an expression, a static
    /// property).
    fn compile_send_ref_var(&mut self, e: &Expr) -> R<Option<Znode>> {
        match &e.kind {
            ExprKind::Var(VarName::Name(n)) if is_simple_cv(&n.name) => {
                Ok(Some(Znode::Cv(self.lookup_cv_w(&n.name))))
            }
            ExprKind::Var(VarName::Name(n)) if &*n.name == b"this" => {
                self.line = e.span.line;
                let (at, _) = self.emit_op(op::FETCH_THIS, Znode::Unused, Znode::Unused, false);
                let r = self.get_temporary_variable();
                (self.ops[at].result_type, self.ops[at].result) = (crate::zend_op::IS_VAR, r);
                Ok(Some(Znode::Var(r)))
            }
            ExprKind::Var(v) if var_by_name(v) => {
                let mut d = Vec::new();
                let v = self.delayed_compile_var_w(e, &mut d, FETCH_W)?;
                self.emit_delayed_w(d);
                Ok(Some(v))
            }
            ExprKind::Dim { .. }
            | ExprKind::Prop {
                nullsafe: false, ..
            } => {
                let mut d = Vec::new();
                let v = self.delayed_compile_var_w(e, &mut d, FETCH_W)?;
                mark_fetch_by_ref(&mut d);
                self.emit_delayed_w(d);
                Ok(Some(v))
            }
            // `zend_compile_static_prop(BP_VAR_W, by_ref)`:
            // `ZEND_FETCH_STATIC_PROP_W` marked `ZEND_FETCH_REF`, into a `VAR`.
            ExprKind::StaticProp { class, name, .. } => Ok(Some(self.compile_static_prop_ref(
                class,
                name,
                op::FETCH_STATIC_PROP_W,
            )?)),
            // `zend_compile_assign_ref` for `BP_VAR_W`.
            ExprKind::AssignRef { target, value } => Ok(Some(self.compile_assign_ref(
                target,
                RefSrc::Expr(value),
                e.span.line,
            )?)),
            _ => Ok(None),
        }
    }

    /// `zend_compile_static_prop` taking a reference (`by_ref`, for
    /// `BP_VAR_W` or `BP_VAR_FUNC_ARG`): `opcode` with `ZEND_FETCH_REF` in
    /// its `extended_value`, its result a `VAR`.
    fn compile_static_prop_ref(
        &mut self,
        class: &php_parser::ast::ClassRef,
        name: &VarName,
        opcode: u8,
    ) -> R<Znode> {
        let at = self.compile_static_prop(class, name, opcode)?;
        let r = self.get_temporary_variable();
        let o = &mut self.ops[at];
        (o.result_type, o.result) = (crate::zend_op::IS_VAR, r);
        o.extended_value |= ZEND_FETCH_REF;
        Ok(Znode::Var(r))
    }

    /// `zend_compile_args` for a callee known at compile time (`fbc`) given
    /// named or unpacked arguments. A named argument in its parameter's
    /// place, with none left out before it, is positional; any other keeps
    /// its name (in `op2`, two cache slots in `result`). An argument whose
    /// parameter the callee declares is sent in that parameter's mode
    /// (`fbc && arg_num != (uint32_t) -1`); one it does not declare, and
    /// any after an unpack (`fbc = NULL`), as to a callee not known at
    /// compile time. An unpack or a name out of place may leave parameters
    /// undefined (`ZEND_CHECK_UNDEF_ARGS` after the sends); an unpack into
    /// a variadic callee, and a name only a variadic parameter collects,
    /// may leave extra named ones (the call op's
    /// `ZEND_FCALL_MAY_HAVE_EXTRA_NAMED_PARAMS`). The count is of the
    /// positional arguments. (The parser has already refused a positional
    /// argument after a named one or an unpack, and an unpack after a named
    /// one.)
    #[allow(clippy::cast_possible_truncation)]
    fn compile_args_fbc(&mut self, args: &php_parser::ast::ArgList, fbc: &Fbc) -> R<u32> {
        use php_parser::ast::ArgKind;
        let mut fbc = Some(fbc);
        let mut arg_count = 0u32;
        let mut may_have_undef = false;
        let mut extra_named = false;
        for (i, a) in args.args.iter().enumerate() {
            let mut arg_num = Some(i as u32 + 1);
            let mut arg_name = None;
            let e = match &a.kind {
                ArgKind::Unpack(e) => {
                    // (Unpack may contain named arguments.)
                    may_have_undef = true;
                    if fbc.is_none_or(|f| f.variadic != Some(false)) {
                        extra_named = true;
                    }
                    fbc = None;
                    self.compile_send_unpack(e, arg_count)?;
                    continue;
                }
                ArgKind::Named { name, value } => {
                    let name = ZStr::from(&name.name[..]);
                    match fbc.and_then(|f| f.arg_num(name.as_bytes())) {
                        // Using named arguments, but passing in order.
                        Some(Some(num)) if num == arg_count + 1 && !may_have_undef => {
                            arg_num = Some(num);
                            arg_count += 1;
                        }
                        Some(num) => {
                            may_have_undef = true;
                            if num.is_none() && fbc.is_some_and(|f| f.variadic != Some(false)) {
                                extra_named = true;
                            }
                            arg_num = num;
                            arg_name = Some(name);
                        }
                        // (No callee, or its parameters' names not known.)
                        None => {
                            may_have_undef = true;
                            extra_named = true;
                            arg_num = None;
                            arg_name = Some(name);
                        }
                    }
                    value
                }
                ArgKind::Positional(e) => {
                    arg_count += 1;
                    e
                }
                // (A placeholder: a partial application's arguments are
                // [`Self::compile_args_partial`]'s.)
                _ => return Err(unsup()),
            };
            // The argument's slot (from 0) when it is sent by position.
            let slot = arg_num.unwrap_or(arg_count).wrapping_sub(1) as usize;
            match fbc
                .zip(arg_num)
                .and_then(|(callee, num)| callee.send_mode(num))
            {
                Some((by_ref, prefer)) => {
                    let (opcode, node) = self.compile_send_known(e, by_ref, prefer)?;
                    let (at, _) = self.emit_op(opcode, node, Znode::Unused, false);
                    self.set_send_target(at, arg_name.as_ref(), slot, true);
                }
                None => {
                    self.compile_send_unknown(e, arg_name.as_ref(), slot, arg_list_line(args))?;
                }
            }
        }
        if may_have_undef {
            self.emit_op(op::CHECK_UNDEF_ARGS, Znode::Unused, Znode::Unused, false);
        }
        self.extra_named_args = extra_named;
        Ok(arg_count)
    }

    /// `ZEND_SEND_UNPACK` of `e` after `arg_count` positional arguments.
    #[allow(clippy::cast_possible_truncation)]
    fn compile_send_unpack(&mut self, e: &Expr, arg_count: u32) -> R<()> {
        let n = self.compile_expr(e)?;
        self.line = e.span.line;
        let (at, _) = self.emit_op(op::SEND_UNPACK, n, Znode::Unused, false);
        let o = &mut self.ops[at];
        o.op2 = arg_count;
        // (`EX_NUM_TO_VAR(arg_count - 1)`, wrapping for none: the handler
        // does not read it.)
        o.result = (crate::vm_stack::CALL_FRAME_SLOT as u32)
            .wrapping_add(arg_count.wrapping_sub(1))
            .wrapping_mul(size_of::<Value>() as u32);
        Ok(())
    }

    /// `zend_compile_args` for a callee unknown at compile time: positional
    /// arguments, `ZEND_SEND_VAL_EX`/`ZEND_SEND_VAR_EX` (a call's result,
    /// sent by `ZEND_SEND_VAR_NO_REF_EX`, not yet). The count.
    #[allow(clippy::cast_possible_truncation)]
    fn compile_args_unknown(&mut self, args: &php_parser::ast::ArgList) -> R<u32> {
        use php_parser::ast::ArgKind;
        // `zend_compile_args_ex` with no `fbc`: an unpack (`ZEND_SEND_UNPACK`)
        // or a named argument (its name in `op2`, two cache slots in
        // `result`) may leave arguments undefined (`ZEND_CHECK_UNDEF_ARGS`
        // after the sends) and extra named ones for a variadic (the call
        // op's `ZEND_FCALL_MAY_HAVE_EXTRA_NAMED_PARAMS`). The count is of
        // the positional ones. (The compile errors of a mix are the old
        // compiler's.)
        let mut arg_count = 0u32;
        let mut may_have_undef = false;
        for a in &args.args {
            let (e, name) = match &a.kind {
                ArgKind::Positional(e) => {
                    arg_count += 1;
                    (e, None)
                }
                ArgKind::Named { name, value } => {
                    may_have_undef = true;
                    (value, Some(ZStr::from(&name.name[..])))
                }
                ArgKind::Unpack(e) => {
                    may_have_undef = true;
                    self.compile_send_unpack(e, arg_count)?;
                    continue;
                }
                // (A placeholder: a partial application's arguments are
                // [`Self::compile_args_partial`]'s.)
                _ => return Err(unsup()),
            };
            let i = arg_count.wrapping_sub(1) as usize;
            self.compile_send_unknown(e, name.as_ref(), i, arg_list_line(args))?;
        }
        if may_have_undef {
            self.emit_op(op::CHECK_UNDEF_ARGS, Znode::Unused, Znode::Unused, false);
        }
        self.extra_named_args = may_have_undef;
        Ok(arg_count)
    }

    /// `zend_compile_args_ex`'s send of one argument `e` to a callee unknown
    /// at compile time (no `fbc`, or an argument number it does not know),
    /// by name (`name`) or as argument `i` (from 0): a send that asks the
    /// callee when it runs whether the parameter is taken by reference.
    ///
    /// A plain variable (`ZEND_AST_VAR`) is sent on `list_line`, the
    /// argument list's own line, which is its first argument's:
    /// `CG(zend_lineno) = zend_ast_get_lineno(ast)` with `ast` the list. So
    /// an undefined variable passed on a later line of the call is reported
    /// on the first argument's line.
    fn compile_send_unknown(
        &mut self,
        e: &Expr,
        name: Option<&ZStr>,
        i: usize,
        list_line: u32,
    ) -> R<()> {
        // `$this` (`is_this_fetch`): `ZEND_FETCH_THIS` to a `VAR`, sent
        // by `ZEND_SEND_VAR_EX`, which makes it a reference for a
        // parameter taken by reference.
        if matches!(&e.kind, ExprKind::Var(VarName::Name(n)) if &*n.name == b"this") {
            self.line = list_line;
            let (at, _) = self.emit_op(op::FETCH_THIS, Znode::Unused, Znode::Unused, false);
            let r = self.get_temporary_variable();
            (self.ops[at].result_type, self.ops[at].result) = (crate::zend_op::IS_VAR, r);
            let (at, _) = self.emit_op(op::SEND_VAR_EX, Znode::Var(r), Znode::Unused, false);
            self.set_send_target(at, name, i, true);
            return Ok(());
        }
        // An element or property, or an auto global, which the callee
        // may take by reference: `ZEND_CHECK_FUNC_ARG`, the fetches for
        // `BP_VAR_FUNC_ARG` (`ZEND_FETCH_*_FUNC_ARG`), `ZEND_SEND_FUNC_ARG`.
        // (Not a short-circuited chain, `$o?->p['x']`: an expression,
        // below.)
        if (matches!(
            e.kind,
            ExprKind::Dim { .. }
                | ExprKind::Prop {
                    nullsafe: false,
                    ..
                }
        ) && !ast_is_short_circuited(e))
            || is_var_by_name(e)
        {
            // (A variable fetched by name is a `ZEND_AST_VAR` too: the
            // check is on the list's line. An element's or a property's is
            // on the line the argument before it left.)
            if is_var_by_name(e) {
                self.line = list_line;
            }
            let (at, _) = self.emit_op(op::CHECK_FUNC_ARG, Znode::Unused, Znode::Unused, false);
            self.set_send_target(at, name, i, false);
            // `zend_compile_var(BP_VAR_FUNC_ARG)`: `zend_compile_var_inner`
            // starts on the argument's line.
            self.line = e.span.line;
            let mut delayed = Vec::new();
            let n = self.delayed_compile_var_w(e, &mut delayed, FETCH_FUNC_ARG)?;
            // `zend_compile_var(..., by_ref = 1)`: the property's fetch
            // makes the reference (`ZEND_FETCH_REF`).
            if let Some(d) = delayed
                .last_mut()
                .filter(|d| d.opcode == op::FETCH_OBJ_FUNC_ARG)
            {
                d.ext |= ZEND_FETCH_REF;
            }
            // (`zend_delayed_compile_dim(..., by_ref)`:
            // `ZEND_FETCH_DIM_REF`.)
            if let Some(d) = delayed
                .last_mut()
                .filter(|d| d.opcode == op::FETCH_DIM_FUNC_ARG)
            {
                d.ext = ZEND_FETCH_DIM_REF;
            }
            self.emit_delayed_w(delayed);
            let (at, _) = self.emit_op(op::SEND_FUNC_ARG, n, Znode::Unused, false);
            self.set_send_target(at, name, i, true);
            return Ok(());
        }
        // A static property: `ZEND_CHECK_FUNC_ARG`, then
        // `ZEND_FETCH_STATIC_PROP_FUNC_ARG` (by reference, `ZEND_FETCH_REF`)
        // and `ZEND_SEND_FUNC_ARG`.
        if let ExprKind::StaticProp {
            class, name: pname, ..
        } = &e.kind
        {
            // (`$o?->c::$p`: short-circuited, an expression, below.)
            if ast_is_short_circuited(e) {
                return self.send_unknown_expr(e, name, i, list_line);
            }
            let (at, _) = self.emit_op(op::CHECK_FUNC_ARG, Znode::Unused, Znode::Unused, false);
            self.set_send_target(at, name, i, false);
            self.line = e.span.line;
            let n = self.compile_static_prop_ref(class, pname, op::FETCH_STATIC_PROP_FUNC_ARG)?;
            let (at, _) = self.emit_op(op::SEND_FUNC_ARG, n, Znode::Unused, false);
            self.set_send_target(at, name, i, true);
            return Ok(());
        }
        // An assignment by reference (`zend_is_passable_by_ref`):
        // `ZEND_CHECK_FUNC_ARG`, its `VAR` (`zend_compile_assign_ref` for
        // `BP_VAR_FUNC_ARG`, not dereferenced), `ZEND_SEND_FUNC_ARG`.
        if let ExprKind::AssignRef { target, value } = &e.kind {
            let (at, _) = self.emit_op(op::CHECK_FUNC_ARG, Znode::Unused, Znode::Unused, false);
            self.set_send_target(at, name, i, false);
            let n = self.compile_assign_ref(target, RefSrc::Expr(value), e.span.line)?;
            let (at, _) = self.emit_op(op::SEND_FUNC_ARG, n, Znode::Unused, false);
            self.set_send_target(at, name, i, true);
            return Ok(());
        }
        self.send_unknown_expr(e, name, i, list_line)
    }

    /// The end of [`Self::compile_send_unknown`]: any other argument,
    /// including a short-circuited chain (`zend_ast_is_short_circuited`),
    /// compiled as an expression, `ZEND_SEND_VAR_EX` for a compiled
    /// variable, `ZEND_SEND_VAR_NO_REF_EX` for a `VAR`, else
    /// `ZEND_SEND_VAL_EX`.
    fn send_unknown_expr(
        &mut self,
        e: &Expr,
        name: Option<&ZStr>,
        i: usize,
        list_line: u32,
    ) -> R<()> {
        // A call (`zend_is_call`) compiled for `BP_VAR_FUNC_ARG`.
        self.func_arg = matches!(
            e.kind,
            ExprKind::Call { .. }
                | ExprKind::MethodCall { .. }
                | ExprKind::StaticCall { .. }
                | ExprKind::Pipe { .. }
        );
        self.send_arg = self.func_arg;
        let n = self.compile_expr(e);
        self.func_arg = false;
        self.send_arg = false;
        let n = n?;
        let opcode = match n {
            Znode::Cv(_) => op::SEND_VAR_EX,
            Znode::Var(_) => op::SEND_VAR_NO_REF_EX,
            _ => op::SEND_VAL_EX,
        };
        // A compiled variable (`zend_try_compile_cv` of a `ZEND_AST_VAR`):
        // sent on the argument list's line.
        if matches!(&e.kind, ExprKind::Var(VarName::Name(_))) && matches!(n, Znode::Cv(_)) {
            self.line = list_line;
        }
        let (at, _) = self.emit_op(opcode, n, Znode::Unused, false);
        self.set_send_target(at, name, i, true);
        Ok(())
    }

    /// `zend_compile_args_ex`'s send of one argument `e` to a parameter a
    /// callee known at compile time declares (`fbc && arg_num != -1`),
    /// taken by reference (`by_ref`: `ARG_SHOULD_BE_SENT_BY_REF`) or not,
    /// `ZEND_SEND_PREFER_REF` (`prefer`: by reference only when it can be):
    /// the send's opcode and operand. A call (`zend_is_call`) or `$GLOBALS`
    /// first, then a variable taken by reference (`ZEND_SEND_REF`), then
    /// any other expression's value.
    fn compile_send_known(&mut self, e: &Expr, by_ref: bool, prefer: bool) -> R<(u8, Znode)> {
        if by_ref {
            // (`ARG_MUST_BE_SENT_BY_REF` unless `PREFER_REF`.)
            if let Some(send) = self.compile_call_arg_to_ref(e, !prefer)? {
                return Ok(send);
            }
            if let Some(n) = self.compile_send_ref_var(e)? {
                return Ok((op::SEND_REF, n));
            }
            return self.compile_other_arg_to_ref(e, !prefer);
        }
        // By value: a variable or a call's result `ZEND_SEND_VAR`, any
        // other value (a temporary, a literal) `ZEND_SEND_VAL`.
        let n = self.compile_expr(e)?;
        let opcode = if matches!(n, Znode::Cv(_) | Znode::Var(_)) {
            op::SEND_VAR
        } else {
            op::SEND_VAL
        };
        Ok((opcode, n))
    }

    /// A send's target (and `ZEND_CHECK_FUNC_ARG`'s): a named argument's
    /// name in `op2` (a literal) and two cache slots in `result`
    /// (`zend_alloc_cache_slots(2)`); a positional one's number in `op2`
    /// and, but for `ZEND_CHECK_FUNC_ARG`, its slot in `result`.
    #[allow(clippy::cast_possible_truncation)]
    fn set_send_target(&mut self, at: usize, name: Option<&ZStr>, i: usize, slot: bool) {
        match name {
            Some(n) => {
                let lit = self.add_literal(Value::Str(n.clone()));
                let cache = self.alloc_cache_slot();
                self.alloc_cache_slot();
                let o = &mut self.ops[at];
                (o.op2_type, o.op2) = (IS_CONST, lit);
                o.result = cache;
            }
            None => {
                let o = &mut self.ops[at];
                o.op2 = i as u32 + 1;
                if slot {
                    o.result = ex_num_to_var(i as u32);
                }
            }
        }
    }

    /// Whether `attrs` hold `#[\Deprecated]` or `#[\NoDiscard]`
    /// (`ZEND_ACC_DEPRECATED`, `ZEND_ACC_NODISCARD`).
    #[must_use]
    pub fn has_call_attribute(&self, attrs: &php_parser::ast::Attributes) -> bool {
        attrs_have_call_notice(&self.ns, attrs)
    }

    /// Whether `attrs` hold `#[\Deprecated]` (`ZEND_ACC_DEPRECATED` of a
    /// class constant).
    #[must_use]
    pub fn has_deprecated_attribute(&self, attrs: &php_parser::ast::Attributes) -> bool {
        attrs.iter().flat_map(|g| &g.attributes).any(|a| {
            let n = self.ns.resolve_class_name(&a.name);
            let n = n.strip_prefix(b"\\").unwrap_or(&n);
            n.eq_ignore_ascii_case(b"deprecated")
        })
    }

    fn plain_class_name(&self, n: &php_parser::ast::Name) -> R<Vec<u8>> {
        let name: &[u8] = &n.name;
        if [&b"self"[..], b"parent", b"static"]
            .iter()
            .any(|k| name.eq_ignore_ascii_case(k))
        {
            // `zend_get_class_fetch_type_ast`: a fully qualified name is no
            // fetch keyword, and `zend_resolve_class_name` refuses it.
            let msg = if n.kind == php_parser::ast::NameKind::FullyQualified {
                format!(
                    "'\\{}' is an invalid class name",
                    php_runtime::message::text(name)
                )
            } else {
                format!(
                    "Cannot use \"{}\" as class name, as it is reserved",
                    php_runtime::message::text(name)
                )
            };
            return Err(cerr(msg, n.span.line));
        }
        Ok(self.ns.resolve_class_name(n))
    }

    /// The generated name of an anonymous class and its parent's resolved
    /// name in lower case (the `ZEND_DECLARE_ANON_CLASS` operands), as
    /// `zend_compile_class_decl` makes them (compiler/decl.rs): the
    /// `extends` name — a `self`/`parent`/`static` fetch keyword is a
    /// compile error the old compiler's message channel carries, so this
    /// pass routes it with `unsup()` — else the first implemented
    /// interface's resolved name, else `class`; the number from the
    /// request-wide anonymous-class counter, pre-incremented, then the
    /// file and the declaration's line.
    #[allow(clippy::cast_possible_truncation)]
    fn anon_class_name(
        &mut self,
        decl: &php_parser::ast::ClassDecl,
    ) -> R<(Vec<u8>, Option<Vec<u8>>)> {
        let file: &[u8] = self.filename.as_ref().map_or(&[], ZStr::as_bytes);
        let res = mint_anon_class_name(decl, &self.ns, file, self.anon_next)?;
        self.anon_next = self.anon_next.wrapping_add(1);
        Ok(res)
    }

    /// `zend_compile_try` without `finally`: the block, a jump past the
    /// handlers, and per `catch` a `ZEND_CATCH` per class (the name and its
    /// lower case as literals, a cache slot, the variable as the result,
    /// the next `catch` in `op2`; `ZEND_LAST_CATCH` on the last), its body
    /// and a jump to the end.
    #[allow(clippy::cast_possible_truncation)]
    fn compile_try(
        &mut self,
        body: &[Stmt],
        catches: &[php_parser::ast::Catch],
        finally: Option<&[Stmt]>,
    ) -> R<()> {
        if catches.is_empty() && finally.is_none() {
            return Err(unsup());
        }
        // "label: try { } must not be equal to try { label: }": a label at
        // the op the `try` would start at is before it (a `ZEND_NOP`), so
        // a `goto` to it from inside leaves the `try` and runs its
        // `finally`.
        if self
            .labels
            .last()
            .is_some_and(|(_, _, at)| *at as usize == self.ops.len())
        {
            self.emit_op(op::NOP, Znode::Unused, Znode::Unused, false);
        }
        let try_catch_offset = self.try_catch.len();
        // `zend_add_try_element`.
        self.try_catch.push(TryCatch {
            try_op: self.ops.len() as u32,
            ..TryCatch::default()
        });
        let orig_try_catch_offset = self.current_try_catch;
        let mut fast_call_var = 0;
        if finally.is_some() {
            fast_call_var = self.get_temporary_variable();
            // `ZEND_FAST_CALL` on the unwind stack.
            self.loop_vars.push(LoopVar {
                opcode: op::FAST_CALL,
                var_type: IS_TMP_VAR,
                var_num: fast_call_var,
                try_catch_offset: try_catch_offset as u32,
            });
        }
        self.current_try_catch = Some(try_catch_offset as u32);
        for st in body {
            self.compile_stmt(st)?;
        }
        let mut jmp_opnums = Vec::new();
        if !catches.is_empty() {
            jmp_opnums.push(self.emit_jump(0));
        }
        for (i, c) in catches.iter().enumerate() {
            let is_last_catch = i + 1 == catches.len();
            self.line = c.span.line;
            let mut jmp_multicatch = Vec::new();
            let mut opnum_catch = 0;
            for (j, class) in c.types.iter().enumerate() {
                let is_last_class = j + 1 == c.types.len();
                if class.is_special("self")
                    || class.is_special("parent")
                    || class.is_special("static")
                {
                    return Err(cerr("Bad class name in the catch statement", c.span.line));
                }
                let resolved = self.plain_class_name(class)?;
                let name: &[u8] = &resolved;
                opnum_catch = self.ops.len();
                if i == 0 && j == 0 {
                    self.try_catch[try_catch_offset].catch_op = opnum_catch as u32;
                }
                let at = self.get_next_op(op::CATCH);
                // `zend_add_class_name_literal`.
                let lit = self.add_literal(Value::Str(ZStr::from(name)));
                self.add_literal(Value::Str(ZStr::from(name.to_ascii_lowercase())));
                let slot = self.alloc_kept_slots(1);
                let result = match &c.var {
                    Some(v) if &*v.name == b"this" => return Err(unsup()),
                    Some(v) => Some(self.lookup_cv_w(&v.name)),
                    None => None,
                };
                let o = &mut self.ops[at];
                (o.op1_type, o.op1) = (IS_CONST, lit);
                o.extended_value = slot;
                match result {
                    Some(cv) => (o.result_type, o.result) = (IS_CV, cv),
                    None => (o.result_type, o.result) = (IS_UNUSED, u32::MAX),
                }
                if is_last_catch && is_last_class {
                    o.extended_value |= ZEND_LAST_CATCH;
                }
                if !is_last_class {
                    jmp_multicatch.push(self.emit_jump(0));
                    let next = self.ops.len() as u32;
                    self.ops[opnum_catch].op2 = next;
                }
            }
            for j in jmp_multicatch {
                self.update_jump_target_to_next(j);
            }
            for st in &c.body {
                self.compile_stmt(st)?;
            }
            if !is_last_catch {
                jmp_opnums.push(self.emit_jump(0));
                let next = self.ops.len() as u32;
                self.ops[opnum_catch].op2 = next;
            }
        }
        for j in jmp_opnums {
            self.update_jump_target_to_next(j);
        }
        if let Some(fin) = finally {
            let opnum_jmp = self.ops.len() as u32 + 1;
            // `ZEND_DISCARD_EXCEPTION` on the unwind stack instead.
            self.loop_vars.pop();
            self.loop_vars.push(LoopVar {
                opcode: op::DISCARD_EXCEPTION,
                var_type: IS_TMP_VAR,
                var_num: fast_call_var,
                try_catch_offset: 0,
            });
            if let Some(st) = fin.first() {
                self.line = st.span.line;
            }
            let at = self.get_next_op(op::FAST_CALL);
            self.ops[at].op1 = try_catch_offset as u32;
            (self.ops[at].result_type, self.ops[at].result) = (IS_TMP_VAR, fast_call_var);
            self.emit_jump(0);
            for st in fin {
                self.compile_stmt(st)?;
            }
            self.try_catch[try_catch_offset].finally_op = opnum_jmp + 1;
            self.try_catch[try_catch_offset].finally_end = self.ops.len() as u32;
            let at = self.get_next_op(op::FAST_RET);
            let o = &mut self.ops[at];
            (o.op1_type, o.op1) = (IS_TMP_VAR, fast_call_var);
            o.op2 = orig_try_catch_offset.unwrap_or(u32::MAX);
            self.update_jump_target_to_next(opnum_jmp as usize);
            self.loop_vars.pop();
        }
        self.current_try_catch = orig_try_catch_offset;
        Ok(())
    }

    /// `zend_compile_switch`: the subject compiled (a loop for `break`, its
    /// temporary freed at the end, `ZEND_FREE_SWITCH`); a jump table
    /// (`ZEND_SWITCH_LONG`/`ZEND_SWITCH_STRING`, a literal array of the
    /// cases' op numbers) when all cases are int literals (five or more
    /// clauses) or non-numeric string literals (two or more); then per case
    /// `ZEND_CASE` (a temporary subject) or `ZEND_IS_EQUAL` into one
    /// temporary and a `ZEND_JMPNZ` (`JMPZ`/`JMPNZ` on the case itself for
    /// a literal `false`/`true` subject); the jump to the default, and the
    /// bodies.
    #[allow(clippy::cast_possible_truncation)]
    fn compile_switch(&mut self, subject: &Expr, cases: &[php_parser::ast::SwitchCase]) -> R<()> {
        if let Some(second) = cases.iter().filter(|c| c.cond.is_none()).nth(1) {
            return Err(cerr(
                "Switch statements may only contain one default clause",
                second.span.line,
            ));
        }
        let expr = self.compile_expr(subject)?;
        self.begin_loop(op::FREE, Some(&expr));
        let case_node = self.get_temporary_variable();
        // `determine_switch_jumptable_type`, `should_use_jumptable`.
        let mut jt_type = None;
        let mut jt_ok = true;
        for c in cases {
            let Some(cond) = &c.cond else { continue };
            let t = match self.eval_const_expr(cond).as_ref().map(Value::kind) {
                Some(php_runtime::Kind::Int(_)) => 1u8,
                Some(php_runtime::Kind::Str(st))
                    if php_runtime::numeric::is_numeric(st.as_bytes()) =>
                {
                    jt_ok = false;
                    break;
                }
                Some(php_runtime::Kind::Str(_)) => 2u8,
                _ => {
                    jt_ok = false;
                    break;
                }
            };
            if jt_type.is_some_and(|x| x != t) {
                jt_ok = false;
                break;
            }
            jt_type = Some(t);
        }
        let jt_type = jt_type.filter(|t| {
            jt_ok
                && if *t == 1 {
                    cases.len() >= 5
                } else {
                    cases.len() >= 2
                }
        });
        let mut switch_op = None;
        if let Some(t) = jt_type {
            let (at, _) = self.emit_op(
                if t == 1 {
                    op::SWITCH_LONG
                } else {
                    op::SWITCH_STRING
                },
                expr.clone(),
                Znode::Const(Value::Null),
                false,
            );
            switch_op = Some(at);
        }
        let mut jmpnz = vec![usize::MAX; cases.len()];
        for (i, c) in cases.iter().enumerate() {
            let Some(cond) = &c.cond else { continue };
            self.line = c.span.line;
            let cn = self.compile_expr(cond)?;
            match &expr {
                Znode::Const(v) if v.as_bool() == Some(false) => {
                    jmpnz[i] = self.emit_cond_jump(op::JMPZ, cn, 0);
                }
                Znode::Const(v) if v.as_bool() == Some(true) => {
                    jmpnz[i] = self.emit_cond_jump(op::JMPNZ, cn, 0);
                }
                _ => {
                    let opcode = if matches!(expr, Znode::Tmp(_) | Znode::Var(_)) {
                        op::CASE
                    } else {
                        op::IS_EQUAL
                    };
                    let (at, _) = self.emit_op(opcode, expr.clone(), cn, false);
                    (self.ops[at].result_type, self.ops[at].result) = (IS_TMP_VAR, case_node);
                    jmpnz[i] = self.emit_cond_jump(op::JMPNZ, Znode::Tmp(case_node), 0);
                }
            }
        }
        let opnum_default_jmp = self.emit_jump(0);
        let mut table: Vec<(Value, u32)> = Vec::new();
        let mut default_at = None;
        for (i, c) in cases.iter().enumerate() {
            if let Some(cond) = &c.cond {
                self.update_jump_target_to_next(jmpnz[i]);
                if switch_op.is_some() {
                    if let Some(v) = self.eval_const_expr(cond) {
                        table.push((v, self.ops.len() as u32));
                    }
                }
            } else {
                self.update_jump_target_to_next(opnum_default_jmp);
                default_at = Some(self.ops.len() as u32);
            }
            for st in &c.body {
                self.compile_stmt(st)?;
            }
        }
        if default_at.is_none() {
            self.update_jump_target_to_next(opnum_default_jmp);
            default_at = Some(self.ops.len() as u32);
        }
        if let Some(at) = switch_op {
            // The jump table, the cases' op numbers (`pass_two` makes them
            // and the default's offsets).
            let mut t = php_runtime::HashTable::with_capacity(table.len());
            for (k, target) in table {
                let key = match k.kind() {
                    php_runtime::Kind::Int(i) => php_runtime::ArrayKey::Int(*i),
                    php_runtime::Kind::Str(st) => php_runtime::ArrayKey::Str(st.clone()),
                    _ => continue,
                };
                // `zend_hash_index_add`/`zend_hash_add`: the first case wins.
                if t.get(&key).is_none() {
                    t.insert(key, Value::Int(i64::from(target)));
                }
            }
            let lit = self.ops[at].op2 as usize;
            self.literals[lit] = Value::Array(php_runtime::ZArray::from_table(t));
            self.ops[at].extended_value = default_at.unwrap_or(0);
        }
        self.end_loop(self.ops.len());
        if matches!(expr, Znode::Tmp(_) | Znode::Var(_)) {
            let (at, _) = self.emit_op(op::FREE, expr, Znode::Unused, false);
            // `ZEND_FREE_SWITCH`.
            self.ops[at].extended_value = 1 << 1;
        }
        Ok(())
    }

    /// `zend_compile_match`: the subject compared (`ZEND_MATCH`'s jump
    /// table when every condition is an int or string constant and there
    /// are two or more, else `ZEND_CASE_STRICT`/`ZEND_IS_IDENTICAL` and a
    /// `JMPNZ` each), `ZEND_MATCH_ERROR` without a default arm, each arm's
    /// value `QM_ASSIGN`ed to the one result, a temporary subject freed.
    #[allow(clippy::cast_possible_truncation)]
    fn compile_match(&mut self, subject: &Expr, arms: &[php_parser::ast::MatchArm]) -> R<Znode> {
        // `ZEND_THROW_IS_EXPR`.
        const THROW_IS_EXPR: u32 = 1;
        let expr = self.compile_expr(subject)?;
        let case_node = self.get_temporary_variable();
        let num_conds: usize = arms
            .iter()
            .filter_map(|a| a.conds.as_ref())
            .map(Vec::len)
            .sum();
        if let Some(second) = arms.iter().filter(|a| a.conds.is_none()).nth(1) {
            return Err(cerr(
                "Match expressions may only contain one default arm",
                second.span.line,
            ));
        }
        let has_default = arms.iter().any(|a| a.conds.is_none());
        let can_jumptable = arms
            .iter()
            .filter_map(|a| a.conds.as_ref())
            .flatten()
            .all(|c| {
                matches!(
                    self.eval_const_expr(c).as_ref().map(Value::kind),
                    Some(php_runtime::Kind::Int(_) | php_runtime::Kind::Str(_))
                )
            });
        let uses_jumptable = can_jumptable && num_conds >= 2;
        let mut match_op = None;
        let mut jmpnz = Vec::new();
        if uses_jumptable {
            let (at, _) = self.emit_op(op::MATCH, expr.clone(), Znode::Const(Value::Null), false);
            match_op = Some(at);
        } else {
            // `can_match_use_jumptable` folded each condition up to the first
            // that is not a constant (`zend_eval_const_expr`): a folded one
            // made a literal on the line then current (the subject's), a
            // literal keeping its own.
            let fold_line = self.line;
            let mut folding = true;
            for c in arms.iter().filter_map(|a| a.conds.as_ref()).flatten() {
                let literal = matches!(
                    c.kind,
                    ExprKind::Int(_) | ExprKind::Float(_) | ExprKind::String(_)
                );
                let folded = if folding && !literal {
                    self.eval_const_expr(c)
                } else {
                    None
                };
                let cn = match folded {
                    Some(v) => {
                        self.line = fold_line;
                        if !matches!(
                            v.kind(),
                            php_runtime::Kind::Int(_) | php_runtime::Kind::Str(_)
                        ) {
                            folding = false;
                        }
                        Znode::Const(v)
                    }
                    None => {
                        if !literal
                            || !matches!(
                                self.eval_const_expr(c).as_ref().map(Value::kind),
                                Some(php_runtime::Kind::Int(_) | php_runtime::Kind::Str(_))
                            )
                        {
                            folding = false;
                        }
                        self.compile_expr(c)?
                    }
                };
                let opcode = if matches!(expr, Znode::Tmp(_) | Znode::Var(_)) {
                    op::CASE_STRICT
                } else {
                    op::IS_IDENTICAL
                };
                let (at, _) = self.emit_op(opcode, expr.clone(), cn, false);
                (self.ops[at].result_type, self.ops[at].result) = (IS_TMP_VAR, case_node);
                jmpnz.push(self.emit_cond_jump(op::JMPNZ, Znode::Tmp(case_node), 0));
            }
        }
        let opnum_default_jmp = if uses_jumptable {
            None
        } else {
            Some(self.emit_jump(0))
        };
        let mut default_at = None;
        let mut table: Vec<(Value, u32)> = Vec::new();
        if !has_default {
            if let Some(j) = opnum_default_jmp {
                self.update_jump_target_to_next(j);
            }
            default_at = Some(self.ops.len() as u32);
            let (at, _) = self.emit_op(op::MATCH_ERROR, expr.clone(), Znode::Unused, false);
            self.ops[at].extended_value = THROW_IS_EXPR;
        }
        let mut result: Option<u32> = None;
        let mut jmp_end = Vec::new();
        let mut cond_count = 0;
        for arm in arms {
            if let Some(conds) = &arm.conds {
                for c in conds {
                    if let Some(&j) = jmpnz.get(cond_count) {
                        self.update_jump_target_to_next(j);
                    }
                    if match_op.is_some() {
                        if let Some(v) = self.eval_const_expr(c) {
                            table.push((v, self.ops.len() as u32));
                        }
                    }
                    cond_count += 1;
                }
            } else {
                if let Some(j) = opnum_default_jmp {
                    self.update_jump_target_to_next(j);
                }
                default_at = Some(self.ops.len() as u32);
            }
            let body = self.compile_expr(&arm.body)?;
            match result {
                None => {
                    let (_, r) = self.emit_op(op::QM_ASSIGN, body, Znode::Unused, true);
                    let Znode::Tmp(rt) = r else {
                        unreachable!("a temporary result")
                    };
                    result = Some(rt);
                }
                Some(rt) => {
                    let (at, _) = self.emit_op(op::QM_ASSIGN, body, Znode::Unused, false);
                    (self.ops[at].result_type, self.ops[at].result) = (IS_TMP_VAR, rt);
                }
            }
            jmp_end.push(self.emit_jump(0));
        }
        for j in jmp_end {
            self.update_jump_target_to_next(j);
        }
        if let Some(at) = match_op {
            let mut t = php_runtime::HashTable::with_capacity(table.len());
            for (k, target) in table {
                let key = match k.kind() {
                    php_runtime::Kind::Int(i) => php_runtime::ArrayKey::Int(*i),
                    php_runtime::Kind::Str(st) => php_runtime::ArrayKey::Str(st.clone()),
                    _ => continue,
                };
                // `zend_hash_index_add`/`zend_hash_add`: the first wins.
                if t.get(&key).is_none() {
                    t.insert(key, Value::Int(i64::from(target)));
                }
            }
            let lit = self.ops[at].op2 as usize;
            self.literals[lit] = Value::Array(php_runtime::ZArray::from_table(t));
            self.ops[at].extended_value = default_at.unwrap_or(0);
        }
        if matches!(expr, Znode::Tmp(_) | Znode::Var(_)) {
            let (at, _) = self.emit_op(op::FREE, expr, Znode::Unused, false);
            // `ZEND_FREE_SWITCH`.
            self.ops[at].extended_value = 1 << 1;
        }
        Ok(result.map_or(Znode::Const(Value::Null), Znode::Tmp))
    }

    /// `zend_begin_loop`: a loop (or `switch`) entered, with what leaving it
    /// early frees (`var`, by `free_opcode`).
    #[allow(clippy::cast_possible_truncation)]
    fn begin_loop(&mut self, free_opcode: u8, var: Option<&Znode>) {
        let parent = self.current_brk_cont;
        self.current_brk_cont = Some(self.brk_cont.len());
        self.brk_cont.push(BrkCont {
            start: if matches!(var, Some(Znode::Tmp(_) | Znode::Var(_))) {
                self.ops.len() as i32
            } else {
                -1
            },
            cont: 0,
            brk: 0,
            parent,
        });
        self.loop_vars.push(match var {
            Some(Znode::Tmp(t)) => LoopVar {
                opcode: free_opcode,
                var_type: IS_TMP_VAR,
                var_num: *t,
                try_catch_offset: 0,
            },
            Some(Znode::Var(t)) => LoopVar {
                opcode: free_opcode,
                var_type: crate::zend_op::IS_VAR,
                var_num: *t,
                try_catch_offset: 0,
            },
            _ => LoopVar {
                opcode: op::NOP,
                var_type: IS_UNUSED,
                var_num: 0,
                try_catch_offset: 0,
            },
        });
    }

    /// `zend_end_loop`: `continue` goes to `cont_addr`, `break` to the next
    /// op.
    #[allow(clippy::cast_possible_truncation)]
    fn end_loop(&mut self, cont_addr: usize) {
        let Some(cur) = self.current_brk_cont else {
            unreachable!("a loop was begun");
        };
        let next = self.ops.len() as u32;
        let e = &mut self.brk_cont[cur];
        e.cont = cont_addr as u32;
        e.brk = next;
        self.current_brk_cont = e.parent;
        self.loop_vars.pop();
    }

    /// `zend_handle_loops_and_finally_ex`: the loop variables of the
    /// `depth` loops left freed (the innermost one's by its own free after
    /// the loop, which `break` reaches). Whether there were that many.
    fn handle_loops_and_finally(&mut self, depth: usize) -> bool {
        self.handle_loops_and_finally_ex(depth, None, true)
    }

    /// [`ZendCompile::handle_loops_and_finally`] for a `return` of
    /// `return_value`: an enclosing `finally` is called first
    /// (`ZEND_FAST_CALL`, the value in its `op2`), a pending exception of an
    /// enclosing `finally` discarded (`ZEND_DISCARD_EXCEPTION`).
    #[allow(clippy::cast_possible_truncation)]
    fn handle_loops_and_finally_ex(
        &mut self,
        mut depth: usize,
        return_value: Option<&Znode>,
        forbid_finally: bool,
    ) -> bool {
        for i in (0..self.loop_vars.len()).rev() {
            let lv = self.loop_vars[i];
            if lv.opcode == op::FAST_CALL {
                let (t2, v2) = match return_value {
                    Some(Znode::Tmp(t)) => (IS_TMP_VAR, *t),
                    Some(Znode::Var(t)) => (crate::zend_op::IS_VAR, *t),
                    Some(Znode::Cv(c)) => (IS_CV, *c),
                    Some(Znode::Const(v)) => (IS_CONST, self.add_literal(v.clone())),
                    _ => (IS_UNUSED, 0),
                };
                let at = self.get_next_op(op::FAST_CALL);
                let o = &mut self.ops[at];
                (o.result_type, o.result) = (IS_TMP_VAR, lv.var_num);
                (o.op2_type, o.op2) = (t2, v2);
                o.op1 = lv.try_catch_offset;
                continue;
            }
            if lv.opcode == op::DISCARD_EXCEPTION {
                if forbid_finally {
                    // `break`/`continue` out of a `finally` block is a compile
                    // error ("jump out of a finally block is disallowed").
                    return false;
                }
                let at = self.get_next_op(op::DISCARD_EXCEPTION);
                let o = &mut self.ops[at];
                (o.op1_type, o.op1) = (IS_TMP_VAR, lv.var_num);
                continue;
            }
            if depth <= 1 {
                return true;
            }
            if lv.opcode == op::NOP {
                depth -= 1;
                continue;
            }
            let at = self.get_next_op(lv.opcode);
            let o = &mut self.ops[at];
            (o.op1_type, o.op1) = (lv.var_type, lv.var_num);
            o.extended_value = ZEND_FREE_ON_RETURN;
            depth -= 1;
        }
        depth == 0
    }

    /// `zend_compile_break_continue` (the warnings of a `continue` that
    /// targets a `switch` are not ported yet).
    #[allow(clippy::cast_possible_truncation)]
    fn compile_break_continue(&mut self, depth: Option<&Expr>, brk: bool) -> R<()> {
        let depth = match depth {
            None => 1,
            Some(Expr {
                kind: ExprKind::Int(i),
                ..
            }) if *i >= 1 => *i as usize,
            Some(_) => return Err(unsup()),
        };
        let Some(cur) = self.current_brk_cont else {
            return Err(unsup());
        };
        if !self.handle_loops_and_finally(depth) {
            return Err(cerr("jump out of a finally block is disallowed", self.line));
        }
        // (`continue` targeting a `switch` is `break`: the switch's
        // `cont` is its end. "\"continue\" targeting switch is equivalent
        // to \"break\"" is the old compiler's warning.)
        let at = self.get_next_op(if brk { ZEND_BRK } else { ZEND_CONT });
        let o = &mut self.ops[at];
        o.op1 = cur as u32;
        o.op2 = depth as u32;
        Ok(())
    }

    /// opcache's dead code elimination (`dce.c`) of a `static` whose
    /// variable nothing else names, in a function opcache optimizes with
    /// its DFA pass and DCE ([`DceStatics`]): a `ZEND_BIND_STATIC` of the
    /// folded initial value (`op2` unused, not a closure's `use`:
    /// neither `ZEND_BIND_IMPLICIT` nor `ZEND_BIND_EXPLICIT`) has no side
    /// effect (`may_have_side_effects`), so it goes with its dead variable
    /// (`MAKE_NOP`). The declaration stays in `static_variables`, which
    /// reflection reads: the variable shows its initial value, not a
    /// reference (opcache `optimize_static_002`). As the DFA pass builds no
    /// SSA for them (`zend_dfa_analyze_op_array`), code with try/catch or
    /// indirect variable access keeps every bind; a variable any other op
    /// names counts as read.
    fn dce_unused_statics(&mut self) {
        // `ZEND_BIND_IMPLICIT`, `ZEND_BIND_EXPLICIT`.
        const BIND_USE: u32 = 2 | 4;
        if !DCE_STATICS.with(std::cell::Cell::get)
            || self.is_main
            || self.static_variables.is_empty()
            || !self.try_catch.is_empty()
            || self.has_indirect_var_access()
        {
            return;
        }
        for i in 0..self.ops.len() {
            let o = self.ops[i];
            if o.opcode != op::BIND_STATIC
                || o.op2_type != IS_UNUSED
                || o.extended_value & BIND_USE != 0
            {
                continue;
            }
            let cv = o.op1;
            let named = self.ops.iter().enumerate().any(|(j, p)| {
                j != i
                    && ((p.op1_type == IS_CV && p.op1 == cv)
                        || (p.op2_type == IS_CV && p.op2 == cv)
                        || (p.result_type == IS_CV && p.result == cv))
            });
            if !named {
                // `MAKE_NOP`.
                let n = &mut self.ops[i];
                n.opcode = op::NOP;
                (n.op1_type, n.op2_type, n.result_type) = (IS_UNUSED, IS_UNUSED, IS_UNUSED);
                (n.op1, n.op2, n.result, n.extended_value) = (0, 0, 0, 0);
            }
        }
    }

    /// `ZEND_FUNC_INDIRECT_VAR_ACCESS` (`zend_build_cfg`): a variable
    /// fetched by name (`ZEND_FETCH_LOCAL`), an include or `eval()`, or a
    /// call of `extract()`, `compact()` or `get_defined_vars()`
    /// (`zend_optimizer_classify_function`, the name as written).
    fn has_indirect_var_access(&self) -> bool {
        // `ZEND_FETCH_LOCAL`.
        const FETCH_LOCAL: u32 = 1 << 2;
        self.ops.iter().any(|o| match o.opcode {
            op::FETCH_R
            | op::FETCH_W
            | op::FETCH_RW
            | op::FETCH_FUNC_ARG
            | op::FETCH_IS
            | op::FETCH_UNSET
            | op::UNSET_VAR
            | op::ISSET_ISEMPTY_VAR => o.extended_value & FETCH_LOCAL != 0,
            op::INCLUDE_OR_EVAL => true,
            op::INIT_FCALL | op::INIT_FCALL_BY_NAME | op::INIT_NS_FCALL_BY_NAME => {
                // (The lower-case unqualified name: an `INIT_FCALL`'s own
                // literal, the last of a by-name call's.)
                let at = o.op2 as usize
                    + match o.opcode {
                        op::INIT_FCALL => 0,
                        op::INIT_FCALL_BY_NAME => 1,
                        _ => 2,
                    };
                self.literals
                    .get(at)
                    .and_then(Value::as_str)
                    .is_some_and(|n| {
                        matches!(
                            n.as_bytes(),
                            b"extract" | b"compact" | b"get_defined_vars" | b"db2_execute"
                        )
                    })
            }
            _ => false,
        })
    }

    /// `pass_two`'s `ZEND_BRK`/`ZEND_CONT` (`zend_get_brk_cont_target`):
    /// each made a `ZEND_JMP` to its loop's `break` or `continue` target.
    fn resolve_brk_cont(&mut self) -> R<()> {
        // `pass_two`'s `ZEND_FAST_CALL`: its `finally`'s first op.
        for o in &mut self.ops {
            if o.opcode == op::FAST_CALL {
                if let Some(tc) = self.try_catch.get(o.op1 as usize) {
                    o.op1 = tc.finally_op;
                }
            }
        }
        for at in 0..self.ops.len() {
            if self.ops[at].opcode == ZEND_GOTO {
                self.resolve_goto_label(at)?;
            }
        }
        for o in &mut self.ops {
            if o.opcode != ZEND_BRK && o.opcode != ZEND_CONT {
                continue;
            }
            let mut levels = o.op2;
            let mut offset = o.op1 as usize;
            let mut jmp_to;
            loop {
                jmp_to = self.brk_cont[offset];
                if levels > 1 {
                    offset = jmp_to.parent.unwrap_or(0);
                }
                levels -= 1;
                if levels == 0 {
                    break;
                }
            }
            o.op1 = if o.opcode == ZEND_BRK {
                jmp_to.brk
            } else {
                jmp_to.cont
            };
            o.op2 = 0;
            o.opcode = op::JMP;
        }
        Ok(())
    }

    /// `zend_resolve_goto_label` of the `ZEND_GOTO` at `at`: its label's op
    /// (an undefined label, or one inside a loop the `goto` is not in, is
    /// the old compiler's error), the frees of the loops it does not leave
    /// made `ZEND_NOP`s (the last of the ops before it: those of the
    /// outermost loops), the op a `ZEND_JMP` there; the call of a
    /// `finally` it does not leave dropped too.
    #[allow(clippy::cast_possible_truncation)]
    fn resolve_goto_label(&mut self, at: usize) -> R<()> {
        let o = self.ops[at];
        let label = self
            .literals
            .get(o.op2 as usize)
            .and_then(Value::as_str)
            .cloned()
            .ok_or_else(|| unsup())?;
        let Some(&(_, dest_brk, dest_op)) = self
            .labels
            .iter()
            .find(|(n, _, _)| n.as_slice() == label.as_bytes())
        else {
            return Err(cerr(
                format!("'goto' to undefined label '{}'", label.to_string_lossy()),
                o.lineno,
            ));
        };
        // (`zval_ptr_dtor_str(label); ZVAL_NULL(label)`: the literal stays.)
        self.literals[o.op2 as usize] = Value::Null;
        let mut remove = o.op1;
        let mut current = (o.extended_value != u32::MAX).then_some(o.extended_value as usize);
        while current != dest_brk {
            let Some(c) = current else {
                return Err(cerr(
                    "'goto' into loop or switch statement is disallowed",
                    o.lineno,
                ));
            };
            if self.brk_cont[c].start >= 0 {
                remove -= 1;
            }
            current = self.brk_cont[c].parent;
        }
        // `zend_check_finally_breakout`: jumping into or out of a `finally`
        // block is disallowed.
        // `tc.finally_end` is the `FAST_RET` op index, so an empty `finally`
        // block (`finally_op == finally_end`) still spans `finally_op..=finally_end`.
        for tc in &self.try_catch {
            if tc.finally_op == 0 {
                continue;
            }
            let in_fin = |op: u32| op >= tc.finally_op && op <= tc.finally_end;
            let src_in = in_fin(at as u32);
            let dst_in = in_fin(dest_op);
            if src_in != dst_in {
                let msg = if src_in {
                    "jump out of a finally block is disallowed"
                } else {
                    "jump into a finally block is disallowed"
                };
                return Err(cerr(msg, o.lineno));
            }
        }
        // A `try` with `finally` the `goto` is in and its label too: its
        // `ZEND_FAST_CALL` is not made.
        for tc in &self.try_catch {
            if tc.try_op as usize > at {
                break;
            }
            if tc.finally_op != 0
                && (at as u32) < tc.finally_op - 1
                && (dest_op > tc.finally_end || dest_op < tc.try_op)
            {
                remove = remove.saturating_sub(1);
            }
        }
        let j = &mut self.ops[at];
        j.opcode = op::JMP;
        (j.op1_type, j.op2_type, j.result_type) = (IS_UNUSED, IS_UNUSED, IS_UNUSED);
        (j.op1, j.op2, j.result, j.extended_value) = (dest_op, 0, 0, 0);
        for n in &mut self.ops[at - remove as usize..at] {
            // `MAKE_NOP`.
            n.opcode = op::NOP;
            (n.op1_type, n.op2_type, n.result_type) = (IS_UNUSED, IS_UNUSED, IS_UNUSED);
            (n.op1, n.op2, n.result, n.extended_value) = (0, 0, 0, 0);
        }
        Ok(())
    }

    /// `zend_compile_foreach` by value into a compiled variable (and key):
    /// `ZEND_FE_RESET_R` of the subject into a temporary (jumping past the
    /// loop for an empty or invalid one), `ZEND_FE_FETCH_R` each element
    /// (its key into a temporary assigned to the key variable), the body,
    /// the jump back, and `ZEND_FE_FREE`. (By reference, destructuring,
    /// and other targets are not ported yet.)
    #[allow(clippy::cast_possible_truncation)]
    fn compile_foreach(
        &mut self,
        subject: &Expr,
        key: Option<&Expr>,
        value: &Expr,
        by_ref: bool,
        body: &Stmt,
        line: u32,
    ) -> R<()> {
        let simple_cv = |e: &Expr| match &e.kind {
            ExprKind::Var(VarName::Name(n)) if is_simple_cv(&n.name) => Some(n.name.clone()),
            _ => None,
        };
        // A value that is not a plain variable is fetched into a `VAR` and
        // assigned from it (a list destructured); a list taking a reference
        // makes the loop by reference (`zend_propagate_list_refs`).
        let value_name = simple_cv(value);
        let by_ref =
            by_ref || matches!(&value.kind, ExprKind::Array { items, .. } if list_has_refs(items));
        // `zend_is_variable(expr_ast) && zend_can_write_to_variable`: by
        // reference, a variable is fetched for writing
        // (`zend_compile_var(BP_VAR_W)`); any other expression is its value.
        // (A call's result, `zend_separate_if_call_and_write`, and a
        // static property are not ported yet.)
        let expr = if by_ref {
            // (`zend_compile_var_inner` starts on the variable's line.)
            self.line = subject.span.line;
            match &subject.kind {
                ExprKind::Var(VarName::Name(n)) if is_simple_cv(&n.name) => {
                    Znode::Cv(self.lookup_cv(&n.name))
                }
                // An auto global: fetched for writing by name.
                ExprKind::Var(v) if var_by_name(v) => {
                    let mut delayed = Vec::new();
                    let var = self.delayed_compile_var_w(subject, &mut delayed, FETCH_W)?;
                    self.emit_delayed_w(delayed);
                    var
                }
                // `$this` (`zend_compile_simple_var` for `BP_VAR_W`):
                // `ZEND_FETCH_THIS` into a `VAR`.
                ExprKind::Var(VarName::Name(n)) if &*n.name == b"this" => {
                    let mut delayed = Vec::new();
                    let var = self.delayed_compile_var_w(subject, &mut delayed, FETCH_W)?;
                    self.emit_delayed_w(delayed);
                    var
                }
                ExprKind::Var(_) => return Err(unsup()),
                // `zend_compile_var(BP_VAR_W, by_ref)` of a static property:
                // `ZEND_FETCH_STATIC_PROP_W` taking a reference.
                ExprKind::StaticProp { class, name, .. } => {
                    self.compile_static_prop_ref(class, name, op::FETCH_STATIC_PROP_W)?
                }
                // A call (`zend_is_call`, a variable here): compiled for
                // `BP_VAR_W`, its result a `VAR` (a function returning by
                // reference gives its reference).
                ExprKind::Call { .. }
                | ExprKind::MethodCall {
                    nullsafe: false, ..
                }
                | ExprKind::StaticCall { .. } => {
                    self.func_arg = true;
                    let n = self.compile_expr(subject);
                    self.func_arg = false;
                    n?
                }
                ExprKind::MethodCall { .. } => return Err(unsup()),
                ExprKind::Dim { .. }
                | ExprKind::Prop {
                    nullsafe: false, ..
                } => {
                    // `zend_compile_var(..., BP_VAR_W, by_ref = 1)`.
                    let mut delayed = Vec::new();
                    let var = self.delayed_compile_var_w(subject, &mut delayed, FETCH_W)?;
                    mark_fetch_by_ref(&mut delayed);
                    self.emit_delayed_w(delayed);
                    var
                }
                // (A nullsafe chain is no writable variable
                // (`zend_can_write_to_variable`): its value.)
                _ => self.compile_expr(subject)?,
            }
        } else {
            self.compile_expr(subject)?
        };
        // (`ZEND_FE_RESET_*` and `ZEND_FE_FETCH_*` are on the line the
        // subject's compile left; only the loop's closing `ZEND_JMP` and
        // `ZEND_FE_FREE` go back to the statement's.)
        let opnum_reset = self.ops.len();
        let (_, reset) = self.emit_op(
            if by_ref {
                op::FE_RESET_RW
            } else {
                op::FE_RESET_R
            },
            expr,
            Znode::Unused,
            true,
        );
        self.begin_loop(op::FE_FREE, Some(&reset));
        let opnum_fetch = self.ops.len();
        let fetch = if by_ref {
            op::FE_FETCH_RW
        } else {
            op::FE_FETCH_R
        };
        match &value_name {
            Some(name) => {
                let value_cv = Znode::Cv(self.lookup_cv_w(name));
                self.emit_op(fetch, reset.clone(), value_cv, false);
            }
            None => {
                let t = self.get_temporary_variable();
                self.emit_op(fetch, reset.clone(), Znode::Var(t), false);
                if let ExprKind::Array { items, syntax } = &value.kind {
                    // `zend_compile_list_assign(NULL, value_ast, &value_node)`.
                    self.compile_list_assign(items, *syntax, Znode::Var(t))?;
                } else if by_ref {
                    // `zend_emit_assign_ref_znode`.
                    let r = self.compile_assign_ref(
                        value,
                        RefSrc::Node(Znode::Var(t)),
                        value.span.line,
                    )?;
                    self.do_free(&r)?;
                } else {
                    // `zend_emit_assign_znode`.
                    let r = self.compile_assign_to(
                        value,
                        AssignSrc::Node(Znode::Var(t)),
                        value.span.line,
                    )?;
                    self.do_free(&r)?;
                }
            }
        }
        if let Some(k) = key {
            // `zend_make_tmp_result`, `zend_emit_assign_znode`.
            let t = self.get_temporary_variable();
            (
                self.ops[opnum_fetch].result_type,
                self.ops[opnum_fetch].result,
            ) = (IS_TMP_VAR, t);
            let r = self.compile_assign_to(k, AssignSrc::Node(Znode::Tmp(t)), k.span.line)?;
            self.do_free(&r)?;
        }
        self.compile_stmt(body)?;
        self.line = line;
        self.emit_jump(opnum_fetch);
        let next = self.ops.len() as u32;
        self.ops[opnum_reset].op2 = next;
        self.ops[opnum_fetch].extended_value = next;
        self.end_loop(opnum_fetch);
        self.emit_op(op::FE_FREE, reset, Znode::Unused, false);
        Ok(())
    }

    /// `zend_compile_func_array_map`: `array_map(f(...), $array)` (the
    /// callback a first-class callable, or a partial application with one
    /// placeholder and literal arguments, of a function or a static
    /// method) compiled as the loop it is: `ZEND_TYPE_ASSERT` of the array
    /// (`array_map()`'s own `TypeError` for anything else),
    /// `ZEND_INIT_ARRAY`, `ZEND_FE_RESET_R`/`ZEND_FE_FETCH_R` of the
    /// elements, the call with each (`zend_partial_apply`), its result
    /// added under the element's key. A callee or class that is no literal
    /// is evaluated once before the loop and copied (`ZEND_COPY_TMP`) for
    /// each call. `None` for any other `array_map()` (not under
    /// `strict_types`, which the internal function's calls would not use),
    /// an ordinary call.
    #[allow(clippy::cast_possible_truncation)]
    fn compile_func_array_map(&mut self, args: &php_parser::ast::ArgList) -> Option<R<Znode>> {
        use php_parser::ast::{ArgKind, Callee, ClassRef, MemberName};
        if self.strict_types {
            return None;
        }
        let [a, b] = args.args.as_slice() else {
            return None;
        };
        let (ArgKind::Positional(callback), ArgKind::Positional(array)) = (&a.kind, &b.kind) else {
            return None;
        };
        let cargs = match &callback.kind {
            ExprKind::Call { args, .. } | ExprKind::StaticCall { args, .. } => args,
            _ => return None,
        };
        if !cargs.is_partial() {
            return None;
        }
        // Each argument a placeholder or a literal (`ZEND_AST_ZVAL`): a
        // pre-bound expression could not be memoized without breaking
        // pass-by-reference.
        for arg in &cargs.args {
            let e = match &arg.kind {
                ArgKind::Placeholder
                | ArgKind::VariadicPlaceholder
                | ArgKind::NamedPlaceholder(_) => continue,
                ArgKind::Positional(e) | ArgKind::Named { value: e, .. } => e,
                _ => return None,
            };
            if !matches!(
                e.kind,
                ExprKind::Int(_) | ExprKind::Float(_) | ExprKind::String(_)
            ) {
                return None;
            }
        }
        // Skip the optimization if the input array is known at compile time to
        // not be an array, before compiling any callee expressions or emitting
        // opcodes (GH-25379).
        if let Some(v) = self.eval_const_expr(array) {
            if v.ty() != php_runtime::ty::ARRAY {
                return None;
            }
        }
        let line = self.line;
        let span = callback.span;
        // `zend_partial_apply` declines it (`assert()`, forbid-dynamic-calls,
        // more than one placeholder, a variadic placeholder after named
        // arguments): the ordinary call.
        self.pipe_partial_apply(callback, &Expr::new(ExprKind::Int(0), span))?;
        let r = (|| -> R<Option<Znode>> {
            // The class (`self`/`parent`/`static` and a name: in the loop as
            // written; an expression: evaluated now, a temporary).
            let class_node = match &callback.kind {
                ExprKind::StaticCall { class, .. } => match &**class {
                    ClassRef::Expr(ce) => Some(match self.compile_expr(ce)? {
                        n @ (Znode::Const(_) | Znode::Tmp(_)) => n,
                        n => self.emit_op(op::QM_ASSIGN, n, Znode::Unused, true).1,
                    }),
                    ClassRef::Name(_) => None,
                },
                _ => None,
            };
            // The function's name (a literal one compiled in the loop as
            // written: it resolves there like a regular call's).
            let func_node = match &callback.kind {
                ExprKind::Call { callee, .. } => match &**callee {
                    Callee::Expr(fe) if !matches!(fe.kind, ExprKind::String(_)) => {
                        Some(match self.compile_expr(fe)? {
                            n @ (Znode::Const(_) | Znode::Tmp(_)) => n,
                            n => self.emit_op(op::QM_ASSIGN, n, Znode::Unused, true).1,
                        })
                    }
                    _ => None,
                },
                ExprKind::StaticCall {
                    name: MemberName::Expr(me),
                    ..
                } => Some(match self.compile_expr(me)? {
                    n @ (Znode::Const(_) | Znode::Tmp(_)) => n,
                    n => self.emit_op(op::QM_ASSIGN, n, Znode::Unused, true).1,
                }),
                _ => None,
            };
            let value = self.get_temporary_variable();
            let value_expr = self.znode_expr(Znode::Tmp(value), span);
            let Some(call) = self.pipe_partial_apply(callback, &value_expr) else {
                return Err(unsup());
            };
            let arr = self.compile_expr(array)?;
            // `ZEND_TYPE_ASSERT`: argument 2 of `array_map()` an array.
            self.line = line;
            let (at, _) = self.emit_op(
                op::TYPE_ASSERT,
                Znode::Const(Value::Str(ZStr::from(&b"array_map"[..]))),
                arr.clone(),
                false,
            );
            self.ops[at].extended_value = (2 << 16) | u32::from(php_runtime::ty::ARRAY);
            let (_, result) = self.emit_op(op::INIT_ARRAY, Znode::Unused, Znode::Unused, true);
            let opnum_reset = self.ops.len();
            let (_, reset) = self.emit_op(op::FE_RESET_R, arr, Znode::Unused, true);
            self.begin_loop(op::FE_FREE, Some(&reset));
            let opnum_fetch = self.ops.len();
            let (_, key) = self.emit_op(op::FE_FETCH_R, reset.clone(), Znode::Tmp(value), true);
            // The loop's call, its callee or class a copy of the one
            // evaluated before the loop.
            let call = match (call.kind, &func_node, &class_node) {
                (ExprKind::Call { args, .. }, Some(f), _) => {
                    let f = match f {
                        Znode::Const(_) => f.clone(),
                        _ => self.emit_op(op::COPY_TMP, f.clone(), Znode::Unused, true).1,
                    };
                    let fe = self.znode_expr(f, span);
                    Expr::new(
                        ExprKind::Call {
                            callee: Box::new(Callee::Expr(fe)),
                            args,
                        },
                        call.span,
                    )
                }
                (ExprKind::StaticCall { class, name, args }, f, c) => {
                    let class = match c {
                        Some(c) => {
                            let c = match c {
                                Znode::Const(_) => c.clone(),
                                _ => self.emit_op(op::COPY_TMP, c.clone(), Znode::Unused, true).1,
                            };
                            Box::new(ClassRef::Expr(self.znode_expr(c, span)))
                        }
                        None => class,
                    };
                    let name = match f {
                        Some(f) => {
                            let f = match f {
                                Znode::Const(_) => f.clone(),
                                _ => self.emit_op(op::COPY_TMP, f.clone(), Znode::Unused, true).1,
                            };
                            MemberName::Expr(Box::new(self.znode_expr(f, span)))
                        }
                        None => name,
                    };
                    Expr::new(ExprKind::StaticCall { class, name, args }, call.span)
                }
                (kind, _, _) => Expr::new(kind, call.span),
            };
            let call_result = self.compile_expr(&call)?;
            let (at, _) = self.emit_op(op::ADD_ARRAY_ELEMENT, call_result, key, false);
            let Znode::Tmp(r) = result else {
                return Err(unsup());
            };
            (self.ops[at].result_type, self.ops[at].result) = (IS_TMP_VAR, r);
            self.emit_jump(opnum_fetch);
            let next = self.ops.len() as u32;
            self.ops[opnum_reset].op2 = next;
            self.ops[opnum_fetch].extended_value = next;
            self.end_loop(opnum_fetch);
            self.emit_op(op::FE_FREE, reset, Znode::Unused, false);
            if let Some(f @ (Znode::Tmp(_) | Znode::Var(_))) = func_node {
                self.emit_op(op::FREE, f, Znode::Unused, false);
            }
            if let Some(c @ (Znode::Tmp(_) | Znode::Var(_))) = class_node {
                self.emit_op(op::FREE, c, Znode::Unused, false);
            }
            Ok(Some(result))
        })();
        match r {
            Ok(Some(z)) => Some(Ok(z)),
            Ok(None) => None,
            Err(e) => Some(Err(e)),
        }
    }

    /// `zend_compile_static_var`: a function's `static $x = init;`: the
    /// variable's bucket in `static_variables` (the initial value when it
    /// folds to a constant), then `ZEND_BIND_STATIC` of a reference to it;
    /// an initialiser that does not fold runs once, behind
    /// `ZEND_BIND_INIT_STATIC_OR_JMP`. (A file's code has them too: its
    /// unit's main function keeps them.)
    #[allow(clippy::cast_possible_truncation)]
    fn compile_static_var(&mut self, sv: &php_parser::ast::StaticVar) -> R<()> {
        // `ZEND_BIND_REF`.
        const BIND_REF: u32 = 1;
        if &*sv.name.name == b"this" {
            return Err(unsup());
        }
        // (A file's code has static variables as a function has: its
        // unit's main function keeps them, `statics_of`.)
        // The bucket's byte offset in `arData` (`sizeof(Bucket)` 32).
        let offset = (self.static_variables.len() * crate::zend_execute::ZEND_BUCKET_SIZE) as u32;
        self.line = sv.span.line;
        let folded = match &sv.default {
            None => Some(Value::Null),
            Some(e) => self.eval_const_expr(e),
        };
        let cv = self.lookup_cv_w(&sv.name.name);
        if let Some(v) = folded {
            self.static_variables.push(v);
            let (at, _) = self.emit_op(op::BIND_STATIC, Znode::Cv(cv), Znode::Unused, false);
            self.ops[at].extended_value = offset | BIND_REF;
            return Ok(());
        }
        self.static_variables.push(Value::Null);
        let jmp = self.ops.len();
        let (at, _) = self.emit_op(
            op::BIND_INIT_STATIC_OR_JMP,
            Znode::Cv(cv),
            Znode::Unused,
            false,
        );
        self.ops[at].extended_value = offset;
        let Some(e) = &sv.default else {
            return Err(unsup());
        };
        let expr = self.compile_expr(e)?;
        self.line = sv.span.line;
        let (at, _) = self.emit_op(op::BIND_STATIC, Znode::Cv(cv), expr, false);
        self.ops[at].extended_value = offset | BIND_REF;
        self.update_jump_target_to_next(jmp);
        Ok(())
    }

    /// `zend_update_jump_target_to_next`: the jump at `opnum` goes to the
    /// next op.
    #[allow(clippy::cast_possible_truncation)]
    fn update_jump_target_to_next(&mut self, opnum: usize) {
        let next = self.ops.len() as u32;
        let o = &mut self.ops[opnum];
        if o.opcode == op::JMP {
            o.op1 = next;
        } else {
            o.op2 = next;
        }
    }

    /// `zend_compile_for_expr_list`: each expression compiled, every result
    /// but the last freed; `true` for an empty list.
    fn compile_for_expr_list(&mut self, list: &[Expr]) -> R<Znode> {
        let mut result = Znode::Const(Value::Bool(true));
        for e in list {
            self.do_free(&result)?;
            result = self.compile_expr(e)?;
        }
        Ok(result)
    }

    /// `zend_emit_final_return`: `return 1;` for a script's main code
    /// (`return_one`), else `return null;`.
    fn emit_final_return(&mut self, return_one: bool) {
        if let Some(rt) = self.return_type {
            if rt.never {
                self.get_next_op(op::VERIFY_NEVER_TYPE);
                return;
            }
            if !rt.void {
                // `zend_emit_return_type_check` of the implicit return: "none
                // returned" unless `mixed`... (`mixed` is checked too: no
                // value is none).
                self.get_next_op(op::VERIFY_RETURN_TYPE);
            }
        }
        let v = if return_one {
            Value::Int(1)
        } else {
            Value::Null
        };
        let ret = if self.returns_ref && !self.is_generator {
            op::RETURN_BY_REF
        } else {
            op::RETURN
        };
        let (at, _) = self.emit_op(ret, Znode::Const(v), Znode::Unused, false);
        self.ops[at].extended_value = u32::MAX;
    }

    /// `zend_compile_top_stmt` over a script, then its final return.
    ///
    /// # Errors
    /// [`Unsupported`] when the script uses what is not ported yet.
    pub fn compile_script(stmts: &[Stmt]) -> R<ZendCompile> {
        Self::compile_script_with(stmts, None, None, None, None, None, None)
    }

    /// [`ZendCompile::compile_script`] with the internal functions a call
    /// may bind at compile time.
    ///
    /// # Errors
    /// [`Unsupported`] when the script uses what is not ported yet.
    pub fn compile_script_with(
        stmts: &[Stmt],
        internal: Option<InternalLookup>,
        ct_constants: Option<crate::compiler::CtConstants>,
        filename: Option<ZStr>,
        declared_class: Option<ClassLookup>,
        class_decl: Option<ClassDeclLookup>,
        class_const: Option<ClassConstLookup>,
    ) -> R<ZendCompile> {
        let env = ZendCompile {
            internal,
            ct_constants,
            filename,
            declared_class,
            class_decl,
            class_const,
            ..ZendCompile::default()
        };
        Self::compile_script_env(stmts, env)
    }

    /// [`ZendCompile::compile_script`] in the environment `env` carries.
    ///
    /// # Errors
    /// [`Unsupported`] when the script uses what is not ported yet.
    pub fn compile_script_env(stmts: &[Stmt], env: ZendCompile) -> R<ZendCompile> {
        UNSUPPORTED_LINE.with(|l| l.set(0));
        UNSUPPORTED_SITE.with(|l| l.set(0));
        UNSUPPORTED_WHAT.with(|w| w.borrow_mut().clear());
        let mut c = env;
        // The functions the file declares at the top level (of the file
        // or of a namespace), by their names in their namespaces.
        let declared = file_functions(stmts);
        c.is_main = true;
        // The only site that fills the table, before any child pass has
        // cloned the `Rc` (so `make_mut` never copies here).
        std::rc::Rc::make_mut(&mut c.declared).extend(declared);
        for s in stmts {
            c.compile_top_stmt(s)?;
        }
        // `zend_emit_final_return(type == ZEND_USER_FUNCTION)`.
        c.emit_final_return(!c.is_eval);
        c.resolve_brk_cont()?;
        Ok(c)
    }

    /// `zend_compile_top_stmt`: a declaration at the top level is bound at
    /// compile time (one inside a block at run time,
    /// `ZEND_DECLARE_FUNCTION`, not ported yet); `namespace` and `use`
    /// set the file's names.
    fn compile_top_stmt(&mut self, s: &Stmt) -> R<()> {
        self.compile_top_stmt_inner(s)?;
        // `namespace` and `use` are statements `zend_compile_stmt`
        // compiles: a tick follows them. (A function's or a class's
        // declaration at the top level is not: no tick.)
        if self.ticks != 0
            && matches!(
                s.kind,
                StmtKind::Namespace { .. } | StmtKind::Use { .. } | StmtKind::GroupUse { .. }
            )
        {
            self.emit_tick();
        }
        Ok(())
    }

    /// [`ZendCompile::compile_top_stmt`]'s body.
    fn compile_top_stmt_inner(&mut self, s: &Stmt) -> R<()> {
        match &s.kind {
            // `zend_compile_top_stmt` of a `ZEND_AST_STMT_LIST` (`{ ... }`):
            // each statement at the top level, a function or a class in it
            // declared at compile time as one outside the braces is.
            StmtKind::Block(b) => {
                for st in b {
                    self.compile_top_stmt(st)?;
                }
                Ok(())
            }
            StmtKind::Function(d) => {
                if let Err(e) = self.compile_func_decl(d) {
                    // A failure in the declaration itself (its
                    // parameters) is the declaration's line.
                    UNSUPPORTED_LINE.with(|l| {
                        if l.get() == 0 {
                            l.set(s.span.line);
                        }
                    });
                    // No record: the old compiler adds its table entry
                    // only after the body compiled (`uf?` before
                    // `add_function`), and a failed declaration's record
                    // would be dropped with the whole compilation anyway.
                    return Err(e);
                }
                // The old compiler's `add_function` (after the body): the
                // function's own record follows anything nested inside it
                // (merged in `compile_func_decl_as`). No op is emitted and
                // no lookup consulted — a top-level function is hoisted,
                // so `idx` stays `None`.
                let name = self.ns.prefix_with_ns(&d.name.name);
                self.record.functions.push(FnRecord {
                    lc: name.to_ascii_lowercase(),
                    name,
                    line: d.span.line,
                    idx: None,
                    uses: None,
                    start: d.span.start,
                    nested: false,
                });
                Ok(())
            }
            StmtKind::Namespace { name, body } => {
                // `zend_compile_namespace`: the imports reset.
                self.ns = NsCtx {
                    current: name.as_ref().map(|n| n.name.clone()),
                    ..NsCtx::default()
                };
                if let Some(b) = body {
                    for st in b {
                        self.compile_top_stmt(st)?;
                    }
                    self.ns = NsCtx::default();
                }
                Ok(())
            }
            StmtKind::Use { kind, uses } => {
                // `zend_compile_use`.
                for u in uses {
                    self.ns.add_use(
                        *kind,
                        u.name.name.clone(),
                        u.alias.as_ref().map(|a| &a.name[..]),
                    );
                }
                Ok(())
            }
            StmtKind::GroupUse { kind, prefix, uses } => {
                // `zend_compile_group_use`: each name after the prefix.
                for u in uses {
                    let k = kind.unwrap_or(u.kind);
                    self.ns.add_use(
                        k,
                        concat_names(&prefix.name, &u.name.name),
                        u.alias.as_ref().map(|a| &a.name[..]),
                    );
                }
                Ok(())
            }
            // A top-level class the old unit bound early: nothing at run
            // time (`zend_compile_class_decl` emits no op for an
            // early-bound class). Any other is `ZEND_DECLARE_CLASS`.
            StmtKind::Class(d)
                if d.name.as_ref().is_some_and(|n| {
                    let mut lc = self.ns.prefix_with_ns(&n.name);
                    lc.make_ascii_lowercase();
                    self.early_bound
                        .as_ref()
                        .is_some_and(|f| (f.0)(&lc, s.span.line).is_some())
                }) =>
            {
                // The early binding happened at compile time (`zend_try_early_bind`
                // in the old compiler): the class exists, no op. Recorded with
                // `early_bound: true` — the C-ops pass never looks up its index.
                let name = d
                    .name
                    .as_ref()
                    .map(|n| self.ns.prefix_with_ns(&n.name))
                    .unwrap_or_default();
                self.record.classes.push(ClassRecord {
                    name,
                    line: s.span.line,
                    start: s.span.start,
                    early_bound: true,
                    // A top-level class the old unit bound early: the one
                    // record shape that can be hoisted (the builder's
                    // `hoisted_classes` = `!nested && can_early_bind`).
                    nested: false,
                });
                Ok(())
            }
            // (`zend_compile_class_decl` straight from
            // `zend_compile_top_stmt`: no tick after it.)
            StmtKind::Class(_) => {
                let ticks = std::mem::take(&mut self.ticks);
                let before = self.record.classes.len();
                let r = self.compile_stmt(s);
                self.ticks = ticks;
                if r.is_ok() && self.class_decl.is_none() && self.record.classes.len() > before {
                    // Standalone mode: top-level classes are not nested, so
                    // `hoisted_class_indices` can select every early-bindable
                    // one (`!record.nested && can_early_bind(decl)`).
                    if let Some(rec) = self.record.classes.last_mut() {
                        rec.nested = false;
                    }
                }
                r
            }
            _ => self.compile_stmt(s),
        }
    }
}

/// The string a literal, or literals concatenated, give as the file parses
/// (`zend_ast_create_concat_op` folds two `ZEND_AST_ZVAL` operands: a
/// string or an integer).
fn parse_folded_string(e: &Expr) -> Option<Vec<u8>> {
    fn scalar(e: &Expr) -> Option<Vec<u8>> {
        match &e.kind {
            ExprKind::Int(i) => Some(i.to_string().into_bytes()),
            _ => parse_folded_string(e),
        }
    }
    match &e.kind {
        ExprKind::String(s) => Some(s.clone()),
        ExprKind::Binary {
            op: BinaryOp::Concat,
            left,
            right,
        } => {
            let mut a = scalar(left)?;
            a.extend(scalar(right)?);
            Some(a)
        }
        _ => None,
    }
}

/// `zend_is_op_long_compatible`: whether `v` converts to an int without
/// an "Implicit conversion" deprecation or an error.
fn is_op_long_compatible(v: &Value) -> bool {
    use php_runtime::convert::{dval_to_lval_silent, is_long_compatible};
    use php_runtime::numeric::{is_numeric_string, Number};
    use php_runtime::Kind;
    match v.kind() {
        Kind::Array(_) => false,
        Kind::Float(d) => is_long_compatible(*d, dval_to_lval_silent(*d)),
        // (`is_numeric_str_function`: trailing data allowed.)
        Kind::Str(s) => match is_numeric_string(s.as_bytes(), true) {
            None => false,
            Some(Number::Float(d)) => is_long_compatible(d, dval_to_lval_silent(d)),
            Some(Number::Int(_)) => true,
        },
        _ => true,
    }
}

/// `zend_binary_op_produces_error`: whether `opcode` of constants `a` and
/// `b` may warn or throw, the operation then left to run time.
#[allow(clippy::float_cmp)]
fn binary_op_produces_error(opcode: u8, a: &Value, b: &Value) -> bool {
    use php_runtime::numeric::is_numeric_string;
    use php_runtime::ty::{ARRAY, STRING};
    if opcode == op::CONCAT || opcode == op::FAST_CONCAT {
        // "Array to string conversion".
        return a.ty() == ARRAY || b.ty() == ARRAY;
    }
    if !matches!(
        opcode,
        op::ADD
            | op::SUB
            | op::MUL
            | op::DIV
            | op::POW
            | op::MOD
            | op::SL
            | op::SR
            | op::BW_OR
            | op::BW_AND
            | op::BW_XOR
    ) {
        // Only the numeric operations throw errors.
        return false;
    }
    if a.ty() == ARRAY || b.ty() == ARRAY {
        // Adding two arrays is allowed; the other operators throw.
        return !(opcode == op::ADD && a.ty() == ARRAY && b.ty() == ARRAY);
    }
    // The bitwise operators of two strings work on their bytes.
    if matches!(opcode, op::BW_OR | op::BW_AND | op::BW_XOR) && a.ty() == STRING && b.ty() == STRING
    {
        return false;
    }
    let non_numeric = |v: &Value| {
        v.as_str()
            .is_some_and(|s| is_numeric_string(s.as_bytes(), false).is_none())
    };
    if non_numeric(a) || non_numeric(b) {
        return true;
    }
    // Casting a float or float string to an int may lose precision.
    if matches!(
        opcode,
        op::SL | op::SR | op::BW_OR | op::BW_AND | op::BW_XOR
    ) && (!is_op_long_compatible(a) || !is_op_long_compatible(b))
    {
        return true;
    }
    // (`zval_get_double` / `zval_get_long` of a scalar raise nothing that
    // matters here.)
    let mut ctx = php_runtime::error::CollectingContext::new();
    let mut dbl = |v: &Value| v.to_double(&mut ctx).unwrap_or_default();
    if opcode == op::DIV && dbl(b) == 0.0 {
        // Division by zero.
        return true;
    }
    if opcode == op::POW && dbl(a) == 0.0 && dbl(b) < 0.0 {
        // `0 ** -n`.
        return true;
    }
    let mut lng = |v: &Value| v.to_long(&mut ctx).unwrap_or_default();
    if opcode == op::MOD && (!is_op_long_compatible(a) || !is_op_long_compatible(b) || lng(b) == 0)
    {
        // A lossy conversion, or modulo by zero.
        return true;
    }
    // A negative shift.
    matches!(opcode, op::SL | op::SR) && lng(b) < 0
}

/// Whether the result of `opcode` of `a` and `b` depends on a float's text
/// (`precision`): `.` of a float, or a comparison involving a float, which
/// compares as a string with a string that is not numeric
/// (`zend_compare_double_to_string`), in arrays too.
fn needs_float_text(opcode: u8, a: &Value, b: &Value) -> bool {
    fn has_float(v: &Value) -> bool {
        match v.kind() {
            php_runtime::Kind::Float(_) => true,
            php_runtime::Kind::Array(t) => t.iter().any(|(_, e)| has_float(e)),
            _ => false,
        }
    }
    match opcode {
        op::CONCAT | op::FAST_CONCAT => {
            a.ty() == php_runtime::ty::DOUBLE || b.ty() == php_runtime::ty::DOUBLE
        }
        op::IS_EQUAL
        | op::IS_NOT_EQUAL
        | op::IS_SMALLER
        | op::IS_SMALLER_OR_EQUAL
        | op::SPACESHIP => has_float(a) || has_float(b),
        _ => false,
    }
}

/// `zend_try_ct_eval_binary_op`: `get_binary_op(opcode)` of constants `a`
/// and `b`, unless `zend_binary_op_produces_error`, at `precision`
/// (`EG(precision)` while compiling), with the diagnostics it raised (C
/// raises them while compiling: a NAN made a string or a bool). `None`
/// when not folded: an operation that may warn or throw, an opcode that is
/// not a binary operation, or one needing a float's text where `precision`
/// is not known.
fn ct_eval_binary_op(
    opcode: u8,
    a: &Value,
    b: &Value,
    precision: Option<i64>,
) -> Option<(Value, Vec<php_runtime::error::Diagnostic>)> {
    use php_runtime::ops;
    if binary_op_produces_error(opcode, a, b)
        || (precision.is_none() && needs_float_text(opcode, a, b))
    {
        return None;
    }
    let mut ctx = php_runtime::error::CollectingContext::new();
    ctx.precision = precision;
    let c = &mut ctx;
    let r = match opcode {
        op::ADD => ops::add(a, b, c),
        op::SUB => ops::sub(a, b, c),
        op::MUL => ops::mul(a, b, c),
        op::DIV => ops::div(a, b, c),
        op::MOD => ops::modulo(a, b, c),
        op::POW => ops::pow(a, b, c),
        op::SL => ops::shift_left(a, b, c),
        op::SR => ops::shift_right(a, b, c),
        op::CONCAT | op::FAST_CONCAT => ops::concat(a, b, c),
        op::BW_OR => ops::bit_or(a, b, c),
        op::BW_AND => ops::bit_and(a, b, c),
        op::BW_XOR => ops::bit_xor(a, b, c),
        op::BOOL_XOR => ops::bool_xor(a, b, c),
        op::IS_IDENTICAL => ops::is_identical(a, b).map(Value::Bool),
        op::IS_NOT_IDENTICAL => ops::is_identical(a, b).map(|r| Value::Bool(!r)),
        op::IS_EQUAL => ops::is_equal(a, b, c).map(Value::Bool),
        op::IS_NOT_EQUAL => ops::is_not_equal(a, b, c).map(Value::Bool),
        op::IS_SMALLER => ops::is_smaller(a, b, c).map(Value::Bool),
        op::IS_SMALLER_OR_EQUAL => ops::is_smaller_or_equal(a, b, c).map(Value::Bool),
        op::SPACESHIP => ops::spaceship(a, b, c),
        _ => return None,
    }
    .ok()?;
    Some((r, ctx.diagnostics))
}

/// [`ct_eval_binary_op`] for `zend_eval_const_expr`'s look ahead: folded
/// only when the operation raises nothing (where it does, the expression
/// is compiled, and its diagnostics raised, once).
pub(crate) fn ct_eval_quiet(
    opcode: u8,
    a: &Value,
    b: &Value,
    precision: Option<i64>,
) -> Option<Value> {
    ct_eval_binary_op(opcode, a, b, precision)
        .filter(|(_, d)| d.is_empty())
        .map(|(v, _)| v)
}

/// `zend_try_ct_eval_unary_op` of `~`: `bitwise_not_function` of a
/// constant unless `zend_unary_op_produces_error` (null and bools throw, a
/// float that is not an integer warns; a string's bytes are inverted).
pub(crate) fn ct_eval_bw_not(v: &Value) -> Option<Value> {
    if v.ty() != php_runtime::ty::STRING
        && (v.ty() <= php_runtime::ty::TRUE || !is_op_long_compatible(v))
    {
        return None;
    }
    php_runtime::ops::bit_not(v, &mut php_runtime::error::CollectingContext::new()).ok()
}

/// `ZEND_ISEMPTY`: `ZEND_ISSET_ISEMPTY_*`'s `empty()` flag.
const ZEND_ISEMPTY: u32 = 1;

/// Not `zend_is_variable` (a variable, a dimension, a property, a static
/// property).
fn is_not_variable(e: &Expr) -> bool {
    !matches!(
        e.kind,
        ExprKind::Var(_)
            | ExprKind::Dim { .. }
            | ExprKind::Prop { .. }
            | ExprKind::StaticProp { .. }
    )
}

/// `ZEND_ARRAY_NOT_PACKED`: `ZEND_INIT_ARRAY`'s flag for an array with a
/// literal string key.
const ZEND_ARRAY_NOT_PACKED: u32 = 1 << 1;
/// `ZEND_ARRAY_SIZE_SHIFT`: where `ZEND_INIT_ARRAY` keeps the size hint.
const ZEND_ARRAY_SIZE_SHIFT: u32 = 2;
/// `MAY_BE_ANY`: every type a value can have (`IS_NULL` to `IS_RESOURCE`).
const MAY_BE_ANY: u32 = 0x3fe;

/// The op of a binary operator (`>`/`>=` swapped onto `<`/`<=`).
pub(crate) fn binary_opcode(bop: BinaryOp) -> Option<(u8, bool)> {
    Some(match bop {
        BinaryOp::Add => (op::ADD, false),
        BinaryOp::Sub => (op::SUB, false),
        BinaryOp::Mul => (op::MUL, false),
        BinaryOp::Concat => (op::CONCAT, false),
        BinaryOp::Equal => (op::IS_EQUAL, false),
        BinaryOp::NotEqual => (op::IS_NOT_EQUAL, false),
        BinaryOp::Less => (op::IS_SMALLER, false),
        BinaryOp::LessEqual => (op::IS_SMALLER_OR_EQUAL, false),
        BinaryOp::Greater => (op::IS_SMALLER, true),
        BinaryOp::GreaterEqual => (op::IS_SMALLER_OR_EQUAL, true),
        BinaryOp::Div => (op::DIV, false),
        BinaryOp::Mod => (op::MOD, false),
        BinaryOp::Pow => (op::POW, false),
        BinaryOp::ShiftLeft => (op::SL, false),
        BinaryOp::ShiftRight => (op::SR, false),
        BinaryOp::BitOr => (op::BW_OR, false),
        BinaryOp::BitAnd => (op::BW_AND, false),
        BinaryOp::BitXor => (op::BW_XOR, false),
        BinaryOp::BoolXor => (op::BOOL_XOR, false),
        BinaryOp::Identical => (op::IS_IDENTICAL, false),
        BinaryOp::NotIdentical => (op::IS_NOT_IDENTICAL, false),
        BinaryOp::Spaceship => (op::SPACESHIP, false),
        _ => return None,
    })
}

/// Whether a constant expression contains `new` (`ZEND_AST_NEW`, which
/// sets `zend_ast_evaluate_ctx.had_side_effects`).
fn has_new(e: &Expr) -> bool {
    struct V(bool);
    impl php_parser::visit::Visitor for V {
        fn visit_expr(&mut self, e: &Expr) {
            if matches!(e.kind, ExprKind::New { .. }) {
                self.0 = true;
            }
            php_parser::visit::walk_expr(self, e);
        }
    }
    let mut v = V(false);
    php_parser::visit::Visitor::visit_expr(&mut v, e);
    v.0
}

/// `zend_const_expr_to_zval` of a default that is a literal (no constant
/// in it): numbers, strings, `true`/`false`/`null`, a negated number,
/// arrays of those.
fn literal_default(e: &Expr) -> Option<Value> {
    use php_runtime::{ArrayKey, HashTable, ZArray};
    match &e.kind {
        ExprKind::Int(i) => Some(Value::Int(*i)),
        ExprKind::Float(f) => Some(Value::Float(*f)),
        ExprKind::String(s) => Some(Value::Str(ZStr::from(&s[..]))),
        ExprKind::Const(n) if n.kind == php_parser::ast::NameKind::Unqualified => {
            let w: &[u8] = &n.name;
            if w.eq_ignore_ascii_case(b"true") {
                Some(Value::Bool(true))
            } else if w.eq_ignore_ascii_case(b"false") {
                Some(Value::Bool(false))
            } else if w.eq_ignore_ascii_case(b"null") {
                Some(Value::Null)
            } else {
                None
            }
        }
        ExprKind::Unary {
            op: php_parser::ast::UnaryOp::Minus,
            expr,
        } => match literal_default(expr)?.kind() {
            php_runtime::Kind::Int(i) => i.checked_neg().map(Value::Int),
            php_runtime::Kind::Float(f) => Some(Value::Float(-f)),
            _ => None,
        },
        ExprKind::Array { items, syntax } if *syntax != php_parser::ast::ArraySyntax::List => {
            // `[]` is the shared empty array (`zend_try_ct_eval_array`).
            if items.is_empty() {
                return Some(Value::Array(ZArray::new()));
            }
            let mut t = HashTable::with_capacity(items.len());
            for it in items {
                let it = it.as_ref()?;
                if it.by_ref || it.unpack {
                    return None;
                }
                let v = literal_default(&it.value)?;
                match &it.key {
                    None => t.push(v).ok()?,
                    Some(k) => match literal_default(k)?.kind() {
                        php_runtime::Kind::Int(i) => {
                            t.insert(ArrayKey::Int(*i), v);
                        }
                        php_runtime::Kind::Str(s) => {
                            t.insert(ArrayKey::from_zstr(s), v);
                        }
                        _ => return None,
                    },
                }
            }
            Some(Value::Array(ZArray::from_table(t)))
        }
        _ => None,
    }
}

/// `MAKE_NOP`.
fn make_nop(o: &mut ZendOp) {
    o.opcode = op::NOP;
    (o.op1_type, o.op2_type, o.result_type) = (IS_UNUSED, IS_UNUSED, IS_UNUSED);
    (o.op1, o.op2, o.result) = (0, 0, 0);
}

/// `zend_is_true` of a literal (a scalar: arrays are not literals here).
fn const_is_true(v: &Value) -> Option<bool> {
    use php_runtime::Kind;
    Some(match v.kind() {
        Kind::Null => false,
        Kind::Bool(b) => *b,
        Kind::Int(i) => *i != 0,
        // `NAN` warns when coerced at run time: never folded.
        Kind::Float(f) if f.is_nan() => return None,
        Kind::Float(f) => *f != 0.0,
        Kind::Str(s) => !(s.is_empty() || s.as_bytes() == b"0"),
        // (`zend_is_true` of an array: whether it has elements.)
        Kind::Array(a) => !a.is_empty(),
        _ => return None,
    })
}

/// `zend_is_smart_branch`: the ops that can branch on their result.
fn is_smart_branch(opcode: u8) -> bool {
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
            | op::ISSET_ISEMPTY_PROP_OBJ
            | op::ISSET_ISEMPTY_STATIC_PROP
            | op::INSTANCEOF
            | op::TYPE_CHECK
            | op::DEFINED
            | op::IN_ARRAY
            | op::ARRAY_KEY_EXISTS
    )
}

/// A file's compile state for names (`zend_file_context`):
/// `FC(current_namespace)` and the import tables `use` fills.
///
/// The three import lists are `Rc`-shared so cloning `NsCtx` into every
/// method, function and closure of a file is an O(1) refcount bump rather
/// than cloning all `use` imports per method (`Rc::make_mut` in `add_use`).
#[derive(Debug, Default, Clone)]
pub struct NsCtx {
    /// The namespace, as written (`None`: the global one).
    pub current: Option<Vec<u8>>,
    /// `FC(imports)`: lower-case alias, imported name.
    pub imports: std::rc::Rc<Vec<(Vec<u8>, Vec<u8>)>>,
    /// `FC(imports_function)`: lower-case alias, imported name.
    pub imports_function: std::rc::Rc<Vec<(Vec<u8>, Vec<u8>)>>,
    /// `FC(imports_const)`: alias (case-sensitive), imported name.
    pub imports_const: std::rc::Rc<Vec<(Vec<u8>, Vec<u8>)>>,
}

impl NsCtx {
    /// `zend_prefix_with_ns`.
    pub fn prefix_with_ns(&self, name: &[u8]) -> Vec<u8> {
        match &self.current {
            Some(ns) => concat_names(ns, name),
            None => name.to_vec(),
        }
    }

    /// `zend_resolve_non_class_name`: the name resolved, and whether it is
    /// fully qualified.
    fn resolve_non_class_name(
        &self,
        n: &php_parser::ast::Name,
        case_sensitive: bool,
        import_sub: &[(Vec<u8>, Vec<u8>)],
    ) -> (Vec<u8>, bool) {
        use php_parser::ast::NameKind;
        let name: &[u8] = &n.name;
        match n.kind {
            NameKind::FullyQualified => return (name.to_vec(), true),
            NameKind::Relative => return (self.prefix_with_ns(name), true),
            _ => {}
        }
        let alias = |a: &[u8]| {
            if case_sensitive {
                a == name
            } else {
                a.eq_ignore_ascii_case(name)
            }
        };
        if let Some((_, imported)) = import_sub.iter().find(|(a, _)| alias(a)) {
            return (imported.clone(), true);
        }
        if let Some(p) = name.iter().position(|&c| c == b'\\') {
            // A qualified name whose first part is an alias.
            if let Some((_, imported)) = self
                .imports
                .iter()
                .find(|(a, _)| a.eq_ignore_ascii_case(&name[..p]))
            {
                return (concat_names(imported, &name[p + 1..]), true);
            }
            return (self.prefix_with_ns(name), true);
        }
        (self.prefix_with_ns(name), false)
    }

    /// `zend_resolve_function_name`.
    fn resolve_function_name(&self, n: &php_parser::ast::Name) -> (Vec<u8>, bool) {
        self.resolve_non_class_name(n, false, &self.imports_function)
    }

    /// `zend_resolve_const_name`.
    fn resolve_const_name(&self, n: &php_parser::ast::Name) -> (Vec<u8>, bool) {
        self.resolve_non_class_name(n, true, &self.imports_const)
    }

    /// `zend_resolve_class_name` (`self`, `parent`, `static` as written;
    /// their compile errors are the old compiler's).
    pub fn resolve_class_name(&self, n: &php_parser::ast::Name) -> Vec<u8> {
        use php_parser::ast::NameKind;
        let name: &[u8] = &n.name;
        if [&b"self"[..], b"parent", b"static"]
            .iter()
            .any(|k| name.eq_ignore_ascii_case(k))
        {
            return name.to_vec();
        }
        match n.kind {
            NameKind::Relative => return self.prefix_with_ns(name),
            NameKind::FullyQualified => return name.to_vec(),
            _ => {}
        }
        match name.iter().position(|&c| c == b'\\') {
            Some(p) => {
                if let Some((_, imported)) = self
                    .imports
                    .iter()
                    .find(|(a, _)| a.eq_ignore_ascii_case(&name[..p]))
                {
                    return concat_names(imported, &name[p + 1..]);
                }
            }
            None => {
                if let Some((_, imported)) = self
                    .imports
                    .iter()
                    .find(|(a, _)| a.eq_ignore_ascii_case(name))
                {
                    return imported.clone();
                }
            }
        }
        self.prefix_with_ns(name)
    }

    /// `zend_compile_use` / `zend_compile_group_use` of one item (its
    /// errors are the old compiler's): the alias given, else the name's
    /// last part, mapped to the name.
    pub(crate) fn add_use(
        &mut self,
        kind: php_parser::ast::UseKind,
        name: Vec<u8>,
        alias: Option<&[u8]>,
    ) {
        use php_parser::ast::UseKind;
        let short = alias.map_or_else(
            || {
                name.rsplit(|&c| c == b'\\')
                    .next()
                    .unwrap_or_default()
                    .to_vec()
            },
            <[u8]>::to_vec,
        );
        match kind {
            UseKind::Class => {
                std::rc::Rc::make_mut(&mut self.imports).push((short.to_ascii_lowercase(), name));
            }
            UseKind::Function => {
                std::rc::Rc::make_mut(&mut self.imports_function)
                    .push((short.to_ascii_lowercase(), name));
            }
            UseKind::Const => {
                std::rc::Rc::make_mut(&mut self.imports_const).push((short, name));
            }
        }
    }
}

/// Result of a single borrowing AST pre-scan for standalone compilation:
/// top-level functions (matching `file_functions`), plus borrowed references
/// to every named class (file-level/stmt-level, then inner) and anonymous
/// class, with its `Rc`-cheap [`NsCtx`] — zero `ClassDecl::clone()` and one
/// walk instead of four.
pub(crate) struct FileDecls<'a> {
    pub functions: Vec<(ZStr, u32)>,
    /// `(decl, ns, line, join_start, top_level)` for file-level/stmt-level named classes.
    pub file_classes: Vec<(&'a php_parser::ast::ClassDecl, NsCtx, u32, u32, bool)>,
    /// `(decl, ns, line)` for named classes nested inside closures/methods.
    pub inner_classes: Vec<(&'a php_parser::ast::ClassDecl, NsCtx, u32)>,
    /// `(decl, ns)` for anonymous classes in document order.
    pub anon_classes: Vec<(&'a php_parser::ast::ClassDecl, NsCtx)>,
    /// The declarations that take a number of `CG(rtd_key_counter)`, in
    /// the order `zend_compile` takes them.
    pub rtd_keys: Vec<RtdKey<'a>>,
}

/// A class declaration that takes a number of `CG(rtd_key_counter)` as
/// `zend_compile_class_decl()` compiles it.
pub(crate) enum RtdKey<'a> {
    /// An anonymous class: its name, as its declaration starts, before its
    /// body and, for `new class(...)`, before the arguments
    /// (`zend_generate_anon_class_name`).
    Anon(&'a php_parser::ast::ClassDecl, NsCtx),
    /// A named class: a runtime definition key as its declaration ends,
    /// after its body, unless it is bound early
    /// (`zend_build_runtime_definition_key`).
    Named {
        decl: &'a php_parser::ast::ClassDecl,
        ns: NsCtx,
        /// Declared by a statement of the file's top level
        /// (`ZEND_ACC_TOP_LEVEL`): only such a class is bound early.
        top_level: bool,
    },
}

/// Scans `stmts` once, borrowing `&'a ClassDecl` references instead of cloning
/// AST nodes, producing the exact same sets and orders as `file_functions`,
/// `file_classes`, `file_inner_classes`, and `file_anon_classes`.
pub(crate) fn scan_file_decls<'a>(stmts: &'a [Stmt]) -> FileDecls<'a> {
    use php_parser::ast::{ClassDecl, ClassMemberKind, Expr, ExprKind, HookBody, NewClass};

    struct Scanner<'a> {
        ns: NsCtx,
        out: FileDecls<'a>,
    }
    impl<'a> Scanner<'a> {
        fn walk_top(&mut self, stmts: &'a [Stmt]) {
            for s in stmts {
                match &s.kind {
                    StmtKind::Function(d) => {
                        let lc = self.ns.prefix_with_ns(&d.name.name).to_ascii_lowercase();
                        self.out
                            .functions
                            .push((ZStr::from(lc.as_slice()), d.span.line));
                        self.scan_attrs(&d.attributes);
                        for p in &d.params {
                            self.scan_attrs(&p.attributes);
                            if let Some(def) = &p.default {
                                self.scan_expr(def);
                            }
                        }
                        self.walk_nested(&d.body, false);
                    }
                    StmtKind::Class(d) => {
                        self.out.file_classes.push((
                            d,
                            self.ns.clone(),
                            s.span.line,
                            s.span.start,
                            true,
                        ));
                        self.scan_class_inner(d);
                        self.out.rtd_keys.push(RtdKey::Named {
                            decl: d,
                            ns: self.ns.clone(),
                            top_level: true,
                        });
                    }
                    // (A block at the top level: its declarations are the
                    // top level's, `zend_compile_top_stmt`.)
                    StmtKind::Block(b) => self.walk_top(b),
                    StmtKind::Namespace { name, body } => {
                        self.ns = NsCtx {
                            current: name.as_ref().map(|n| n.name.clone()),
                            ..NsCtx::default()
                        };
                        if let Some(b) = body {
                            self.walk_top(b);
                            self.ns = NsCtx::default();
                        }
                    }
                    StmtKind::Use { kind, uses } => {
                        for u in uses {
                            self.ns.add_use(
                                *kind,
                                u.name.name.clone(),
                                u.alias.as_ref().map(|a| &a.name[..]),
                            );
                        }
                    }
                    StmtKind::GroupUse { kind, prefix, uses } => {
                        for u in uses {
                            self.ns.add_use(
                                kind.unwrap_or(u.kind),
                                concat_names(&prefix.name, &u.name.name),
                                u.alias.as_ref().map(|a| &a.name[..]),
                            );
                        }
                    }
                    _ => self.walk_stmt(s, false),
                }
            }
        }

        fn walk_nested(&mut self, stmts: &'a [Stmt], in_inner: bool) {
            for s in stmts {
                self.walk_stmt(s, in_inner);
            }
        }

        #[allow(clippy::too_many_lines)]
        fn walk_stmt(&mut self, s: &'a Stmt, in_inner: bool) {
            match &s.kind {
                StmtKind::Class(d) => {
                    if in_inner {
                        self.out
                            .inner_classes
                            .push((d, self.ns.clone(), d.span.line));
                    } else {
                        self.out.file_classes.push((
                            d,
                            self.ns.clone(),
                            s.span.line,
                            s.span.start,
                            false,
                        ));
                    }
                    self.scan_class_inner(d);
                    self.out.rtd_keys.push(RtdKey::Named {
                        decl: d,
                        ns: self.ns.clone(),
                        top_level: false,
                    });
                }
                StmtKind::Function(d) => {
                    self.scan_attrs(&d.attributes);
                    for p in &d.params {
                        self.scan_attrs(&p.attributes);
                        if let Some(def) = &p.default {
                            self.scan_expr(def);
                        }
                    }
                    self.walk_nested(&d.body, in_inner);
                }
                StmtKind::Block(b) | StmtKind::Namespace { body: Some(b), .. } => {
                    self.walk_nested(b, in_inner);
                }
                StmtKind::If {
                    branches,
                    else_branch,
                } => {
                    for b in branches {
                        self.scan_expr(&b.cond);
                        self.walk_stmt(&b.body, in_inner);
                    }
                    if let Some(e) = else_branch {
                        self.walk_stmt(e, in_inner);
                    }
                }
                StmtKind::While { cond, body } | StmtKind::DoWhile { body, cond } => {
                    // (`zend_compile_while`: the body, then the condition.)
                    let mark = self.out.rtd_keys.len();
                    self.scan_expr(cond);
                    let cond_keys = self.out.rtd_keys.split_off(mark);
                    self.walk_stmt(body, in_inner);
                    self.out.rtd_keys.extend(cond_keys);
                }
                StmtKind::For {
                    init,
                    cond,
                    step,
                    body,
                } => {
                    // (`zend_compile_for`: the initialisers, the body, the
                    // steps, then the conditions.)
                    for e in init {
                        self.scan_expr(e);
                    }
                    let mark = self.out.rtd_keys.len();
                    for e in cond {
                        self.scan_expr(e);
                    }
                    let cond_keys = self.out.rtd_keys.split_off(mark);
                    for e in step {
                        self.scan_expr(e);
                    }
                    let step_keys = self.out.rtd_keys.split_off(mark);
                    self.walk_stmt(body, in_inner);
                    self.out.rtd_keys.extend(step_keys);
                    self.out.rtd_keys.extend(cond_keys);
                }
                StmtKind::Foreach {
                    subject,
                    key,
                    value,
                    body,
                    ..
                } => {
                    self.scan_expr(subject);
                    if let Some(k) = key {
                        self.scan_expr(k);
                    }
                    self.scan_expr(value);
                    self.walk_stmt(body, in_inner);
                }
                StmtKind::Switch { subject, cases } => {
                    // (`zend_compile_switch`: every case's value, then the
                    // cases' statements.)
                    self.scan_expr(subject);
                    let mut body_keys = Vec::new();
                    for c in cases {
                        if let Some(v) = &c.cond {
                            self.scan_expr(v);
                        }
                        let at = self.out.rtd_keys.len();
                        self.walk_nested(&c.body, in_inner);
                        body_keys.extend(self.out.rtd_keys.drain(at..));
                    }
                    self.out.rtd_keys.extend(body_keys);
                }
                StmtKind::Try {
                    body,
                    catches,
                    finally,
                } => {
                    self.walk_nested(body, in_inner);
                    for c in catches {
                        self.walk_nested(&c.body, in_inner);
                    }
                    if let Some(f) = finally {
                        self.walk_nested(f, in_inner);
                    }
                }
                StmtKind::Declare { directives, body } => {
                    for d in directives {
                        self.scan_expr(&d.value);
                    }
                    if let Some(b) = body {
                        self.walk_stmt(b, in_inner);
                    }
                }
                StmtKind::Expr(e)
                | StmtKind::Return(Some(e))
                | StmtKind::Break(Some(e))
                | StmtKind::Continue(Some(e)) => self.scan_expr(e),
                StmtKind::Echo(es) | StmtKind::Unset(es) | StmtKind::Global(es) => {
                    for e in es {
                        self.scan_expr(e);
                    }
                }
                StmtKind::Static(vars) => {
                    for sv in vars {
                        if let Some(d) = &sv.default {
                            self.scan_expr(d);
                        }
                    }
                }
                StmtKind::Const { consts, attributes } => {
                    self.scan_attrs(attributes);
                    for c in consts {
                        self.scan_expr(&c.value);
                    }
                }
                _ => {}
            }
        }

        fn scan_class_inner(&mut self, c: &'a ClassDecl) {
            self.scan_attrs(&c.attributes);
            for m in &c.members {
                match &m.kind {
                    ClassMemberKind::Property(g) => {
                        self.scan_attrs(&g.attributes);
                        for p in &g.props {
                            if let Some(d) = &p.default {
                                self.scan_expr(d);
                            }
                            if let Some(hooks) = &p.hooks {
                                self.scan_hooks(hooks);
                            }
                        }
                    }
                    ClassMemberKind::Const(g) => {
                        self.scan_attrs(&g.attributes);
                        for c in &g.consts {
                            self.scan_expr(&c.value);
                        }
                    }
                    ClassMemberKind::EnumCase(ec) => {
                        self.scan_attrs(&ec.attributes);
                        if let Some(v) = &ec.value {
                            self.scan_expr(v);
                        }
                    }
                    ClassMemberKind::Method(md) => {
                        self.scan_attrs(&md.attributes);
                        for p in &md.params {
                            self.scan_attrs(&p.attributes);
                            if let Some(d) = &p.default {
                                self.scan_expr(d);
                            }
                            if let Some(hooks) = &p.hooks {
                                self.scan_hooks(hooks);
                            }
                        }
                        if let Some(b) = &md.body {
                            self.walk_nested(b, true);
                        }
                    }
                    ClassMemberKind::TraitUse(_) => {}
                }
            }
        }

        fn scan_hooks(&mut self, hooks: &'a [php_parser::ast::PropertyHook]) {
            for h in hooks {
                self.scan_attrs(&h.attributes);
                if let Some(ps) = &h.params {
                    for p in ps {
                        self.scan_attrs(&p.attributes);
                        if let Some(d) = &p.default {
                            self.scan_expr(d);
                        }
                    }
                }
                match &h.body {
                    HookBody::None => {}
                    HookBody::Block(b) => self.walk_nested(b, true),
                    HookBody::Expr(e) => self.scan_expr(e),
                }
            }
        }

        fn scan_attrs(&mut self, attrs: &'a [php_parser::ast::AttributeGroup]) {
            for g in attrs {
                for a in &g.attributes {
                    if let Some(al) = &a.args {
                        self.scan_args(al);
                    }
                }
            }
        }

        fn scan_args(&mut self, al: &'a php_parser::ast::ArgList) {
            for a in &al.args {
                match &a.kind {
                    php_parser::ast::ArgKind::Positional(e)
                    | php_parser::ast::ArgKind::Unpack(e)
                    | php_parser::ast::ArgKind::Named { value: e, .. } => self.scan_expr(e),
                    _ => {}
                }
            }
        }

        #[allow(clippy::too_many_lines)]
        fn scan_expr(&mut self, e: &'a Expr) {
            match &e.kind {
                ExprKind::Int(_)
                | ExprKind::Float(_)
                | ExprKind::String(_)
                | ExprKind::Const(_)
                | ExprKind::MagicConst(_) => {}
                ExprKind::New { class, args } => {
                    // (`zend_compile_new`: the class, then the arguments.)
                    let mark = self.out.rtd_keys.len();
                    self.scan_args(args);
                    let arg_keys = self.out.rtd_keys.split_off(mark);
                    match class.as_ref() {
                        NewClass::Name(_) => {}
                        NewClass::Expr(x) => self.scan_expr(x),
                        NewClass::Anonymous(c) => {
                            self.out.anon_classes.push((c, self.ns.clone()));
                            self.out.rtd_keys.push(RtdKey::Anon(c, self.ns.clone()));
                            self.scan_class_inner(c);
                        }
                    }
                    self.out.rtd_keys.extend(arg_keys);
                }
                ExprKind::Closure(c) => {
                    self.scan_attrs(&c.attributes);
                    for p in &c.params {
                        self.scan_attrs(&p.attributes);
                        if let Some(d) = &p.default {
                            self.scan_expr(d);
                        }
                    }
                    self.walk_nested(&c.body, true);
                }
                ExprKind::ArrowFn(a) => {
                    self.scan_attrs(&a.attributes);
                    for p in &a.params {
                        self.scan_attrs(&p.attributes);
                        if let Some(d) = &p.default {
                            self.scan_expr(d);
                        }
                    }
                    self.scan_expr(&a.body);
                }
                ExprKind::Interpolated(parts) | ExprKind::ShellExec(parts) => {
                    for p in parts {
                        if let php_parser::ast::InterpPart::Expr { expr, .. } = p {
                            self.scan_expr(expr);
                        }
                    }
                }
                ExprKind::Array { items, .. } => {
                    for it in items.iter().flatten() {
                        if let Some(k) = &it.key {
                            self.scan_expr(k);
                        }
                        self.scan_expr(&it.value);
                    }
                }
                ExprKind::ClassConst { class, name } => {
                    if let php_parser::ast::ClassRef::Expr(x) = class.as_ref() {
                        self.scan_expr(x);
                    }
                    if let php_parser::ast::MemberName::Expr(x) = name {
                        self.scan_expr(x);
                    }
                }
                ExprKind::ClassName(class) => {
                    if let php_parser::ast::ClassRef::Expr(x) = class.as_ref() {
                        self.scan_expr(x);
                    }
                }
                ExprKind::Var(n) => {
                    if let php_parser::ast::VarName::Expr(x) = n {
                        self.scan_expr(x);
                    }
                }
                ExprKind::Dim { base, index } => {
                    self.scan_expr(base);
                    if let Some(i) = index {
                        self.scan_expr(i);
                    }
                }
                ExprKind::Prop { object, name, .. } => {
                    self.scan_expr(object);
                    if let php_parser::ast::MemberName::Expr(x) = name {
                        self.scan_expr(x);
                    }
                }
                ExprKind::StaticProp { class, name, .. } => {
                    if let php_parser::ast::ClassRef::Expr(x) = class.as_ref() {
                        self.scan_expr(x);
                    }
                    if let php_parser::ast::VarName::Expr(x) = name {
                        self.scan_expr(x);
                    }
                }
                ExprKind::Call { callee, args } => {
                    if let php_parser::ast::Callee::Expr(c) = callee.as_ref() {
                        self.scan_expr(c);
                    }
                    self.scan_args(args);
                }
                ExprKind::MethodCall {
                    object, name, args, ..
                } => {
                    self.scan_expr(object);
                    if let php_parser::ast::MemberName::Expr(x) = name {
                        self.scan_expr(x);
                    }
                    self.scan_args(args);
                }
                ExprKind::StaticCall { class, name, args } => {
                    if let php_parser::ast::ClassRef::Expr(x) = class.as_ref() {
                        self.scan_expr(x);
                    }
                    if let php_parser::ast::MemberName::Expr(x) = name {
                        self.scan_expr(x);
                    }
                    self.scan_args(args);
                }
                ExprKind::Assign { target, value }
                | ExprKind::AssignOp { target, value, .. }
                | ExprKind::AssignRef { target, value } => {
                    let mark = self.out.rtd_keys.len();
                    self.scan_expr(target);
                    if matches!(e.kind, ExprKind::Assign { .. })
                        && matches!(target.kind, ExprKind::Array { .. })
                    {
                        // (`zend_compile_assign` of a list: the value, then
                        // the list.)
                        let list_keys = self.out.rtd_keys.split_off(mark);
                        self.scan_expr(value);
                        self.out.rtd_keys.extend(list_keys);
                    } else {
                        self.scan_expr(value);
                    }
                }
                ExprKind::Binary { left, right, .. } | ExprKind::Pipe { left, right } => {
                    self.scan_expr(left);
                    self.scan_expr(right);
                }
                ExprKind::Unary { expr, .. }
                | ExprKind::Cast { expr, .. }
                | ExprKind::Include { expr, .. }
                | ExprKind::VoidCast(expr)
                | ExprKind::Empty(expr)
                | ExprKind::Silence(expr)
                | ExprKind::Print(expr)
                | ExprKind::YieldFrom(expr)
                | ExprKind::Throw(expr) => self.scan_expr(expr),
                ExprKind::IncDec { var, .. } => self.scan_expr(var),
                ExprKind::Isset(vars) => {
                    for x in vars {
                        self.scan_expr(x);
                    }
                }
                ExprKind::Instanceof { expr, class } => {
                    self.scan_expr(expr);
                    if let php_parser::ast::ClassRef::Expr(x) = class.as_ref() {
                        self.scan_expr(x);
                    }
                }
                ExprKind::Conditional {
                    cond, then, else_, ..
                } => {
                    self.scan_expr(cond);
                    if let Some(t) = then {
                        self.scan_expr(t);
                    }
                    self.scan_expr(else_);
                }
                ExprKind::Yield { key, value } => {
                    if let Some(k) = key {
                        self.scan_expr(k);
                    }
                    if let Some(x) = value {
                        self.scan_expr(x);
                    }
                }
                ExprKind::Match { subject, arms } => {
                    // (`zend_compile_match`: every arm's conditions, then
                    // the arms' bodies.)
                    self.scan_expr(subject);
                    let mut body_keys = Vec::new();
                    for a in arms {
                        if let Some(c) = &a.conds {
                            for x in c {
                                self.scan_expr(x);
                            }
                        }
                        let at = self.out.rtd_keys.len();
                        self.scan_expr(&a.body);
                        body_keys.extend(self.out.rtd_keys.drain(at..));
                    }
                    self.out.rtd_keys.extend(body_keys);
                }
            }
        }
    }

    let mut scanner = Scanner {
        ns: NsCtx::default(),
        out: FileDecls {
            functions: Vec::new(),
            file_classes: Vec::new(),
            inner_classes: Vec::new(),
            anon_classes: Vec::new(),
            rtd_keys: Vec::new(),
        },
    };
    scanner.walk_top(stmts);
    scanner.out
}

/// Collects the implicit by-value variable captures of an arrow function
/// (`fn(...) => expr`) in evaluation order, excluding its own parameters,
/// `$this`, auto-globals, and variables scoped inside nested non-arrow
/// closures, functions, or class bodies.
fn collect_arrow_uses(a: &php_parser::ast::ArrowFn) -> Vec<(Vec<u8>, bool, bool)> {
    use php_parser::ast::{ClassDecl, Expr, ExprKind, Stmt, StmtKind, VarName};
    use php_parser::visit::{walk_expr, Visitor};

    struct ArrowUses<'a> {
        shadowed: Vec<&'a [u8]>,
        out: Vec<(Vec<u8>, bool, bool)>,
    }
    impl<'a> ArrowUses<'a> {
        fn record(&mut self, name: &[u8]) {
            if name == b"this"
                || crate::compiler::decl::is_superglobal_or_globals(name)
                || self.shadowed.contains(&name)
                || self.out.iter().any(|(n, _, _)| n.as_slice() == name)
            {
                return;
            }
            self.out.push((name.to_vec(), false, true));
        }
    }
    impl Visitor for ArrowUses<'_> {
        fn visit_class(&mut self, _c: &ClassDecl) {
            // Class member bodies have their own variable scope; `new class($x)`
            // constructor arguments are still visited by `walk_expr`.
        }
        fn visit_stmt(&mut self, s: &Stmt) {
            if matches!(s.kind, StmtKind::Function(_) | StmtKind::Class(_)) {
                return;
            }
            php_parser::visit::walk_stmt(self, s);
        }
        fn visit_expr(&mut self, e: &Expr) {
            match &e.kind {
                ExprKind::Var(VarName::Name(id)) => self.record(&id.name),
                ExprKind::Closure(c) => {
                    for u in &c.uses {
                        self.record(&u.name.name);
                    }
                }
                ExprKind::ArrowFn(inner) => {
                    // Collect nested arrow captures with its own param shadows
                    // and propagate any unshadowed ones to the enclosing arrow.
                    for (name, _, _) in collect_arrow_uses(inner) {
                        self.record(&name);
                    }
                }
                _ => walk_expr(self, e),
            }
        }
    }

    let mut v = ArrowUses {
        shadowed: a.params.iter().map(|p| p.name.name.as_ref()).collect(),
        out: Vec::new(),
    };
    v.visit_expr(&a.body);
    v.out
}

/// Mints the generated runtime name and lower-cased parent name of an
/// anonymous class (`{prefix}@anonymous\0{file}:{line}${number:x}`), matching
/// `compiler/decl.rs`. Shared between `ZendCompile::anon_class_name` and
/// `include.rs`'s standalone single-compile pre-minting.
pub(crate) fn mint_anon_class_name(
    decl: &php_parser::ast::ClassDecl,
    ns: &NsCtx,
    file: &[u8],
    number: u32,
) -> R<(Vec<u8>, Option<Vec<u8>>)> {
    let parent = match &decl.extends {
        Some(n) => {
            if n.name.eq_ignore_ascii_case(b"self")
                || n.name.eq_ignore_ascii_case(b"parent")
                || n.name.eq_ignore_ascii_case(b"static")
            {
                return Err(unsup());
            }
            Some(ns.resolve_class_name(n))
        }
        None => None,
    };
    let prefix = parent.as_ref().map_or_else(
        || {
            decl.implements.first().map_or_else(
                || "class".to_string(),
                |i| php_runtime::message::text(&ns.resolve_class_name(i)).into_owned(),
            )
        },
        |p| php_runtime::message::text(p).into_owned(),
    );
    let mut v = php_runtime::message::bytes(&format!("{prefix}@anonymous")).into_owned();
    v.push(0);
    v.extend_from_slice(&php_runtime::message::bytes(&format!(
        "{}:{}${number:x}",
        php_runtime::message::text(file),
        decl.span.line
    )));
    Ok((v, parent.map(|p| p.to_ascii_lowercase())))
}

/// The anonymous classes of a file (`new class {...}` anywhere: at the top
/// level, in a function, a method, a closure, another anonymous class),
/// each with the names in effect where it is: their methods compile with
/// the file's, as `zend_compile_class_decl` compiles one where the
/// expression is. Copies of their declarations, by their start byte (the
/// key `ZEND_DECLARE_ANON_CLASS` finds each by).
#[must_use]
pub fn file_anon_classes(stmts: &[Stmt]) -> Vec<(php_parser::ast::ClassDecl, NsCtx)> {
    use php_parser::visit::{walk_class, Visitor};
    struct Anon {
        ns: NsCtx,
        out: Vec<(php_parser::ast::ClassDecl, NsCtx)>,
    }
    impl Visitor for Anon {
        fn visit_class(&mut self, c: &php_parser::ast::ClassDecl) {
            if c.name.is_none() {
                self.out.push((c.clone(), self.ns.clone()));
            }
            walk_class(self, c);
        }
    }
    fn walk(stmts: &[Stmt], v: &mut Anon) {
        for s in stmts {
            match &s.kind {
                StmtKind::Namespace { name, body } => {
                    v.ns = NsCtx {
                        current: name.as_ref().map(|n| n.name.clone()),
                        ..NsCtx::default()
                    };
                    if let Some(b) = body {
                        walk(b, v);
                        v.ns = NsCtx::default();
                    }
                }
                StmtKind::Use { kind, uses } => {
                    for u in uses {
                        v.ns.add_use(
                            *kind,
                            u.name.name.clone(),
                            u.alias.as_ref().map(|a| &a.name[..]),
                        );
                    }
                }
                StmtKind::GroupUse { kind, prefix, uses } => {
                    for u in uses {
                        v.ns.add_use(
                            kind.unwrap_or(u.kind),
                            concat_names(&prefix.name, &u.name.name),
                            u.alias.as_ref().map(|a| &a.name[..]),
                        );
                    }
                }
                _ => v.visit_stmt(s),
            }
        }
    }
    let mut v = Anon {
        ns: NsCtx::default(),
        out: Vec::new(),
    };
    walk(stmts, &mut v);
    v.out
}

/// The named classes of a file that [`file_classes`] does not reach
/// (`known`: the addresses of those it found): declared in the body of a
/// closure, an arrow function or a method, when that runs. With the names
/// in effect where each is.
#[must_use]
pub fn file_inner_classes(
    stmts: &[Stmt],
    known: &[usize],
) -> Vec<(php_parser::ast::ClassDecl, NsCtx)> {
    use php_parser::visit::{walk_class, Visitor};
    struct Inner<'k> {
        ns: NsCtx,
        known: &'k [usize],
        out: Vec<(php_parser::ast::ClassDecl, NsCtx)>,
    }
    impl Visitor for Inner<'_> {
        fn visit_class(&mut self, c: &php_parser::ast::ClassDecl) {
            if c.name.is_some() && !self.known.contains(&(std::ptr::from_ref(c) as usize)) {
                self.out.push((c.clone(), self.ns.clone()));
            }
            walk_class(self, c);
        }
    }
    fn walk(stmts: &[Stmt], v: &mut Inner<'_>) {
        for s in stmts {
            match &s.kind {
                StmtKind::Namespace { name, body } => {
                    v.ns = NsCtx {
                        current: name.as_ref().map(|n| n.name.clone()),
                        ..NsCtx::default()
                    };
                    if let Some(b) = body {
                        walk(b, v);
                        v.ns = NsCtx::default();
                    }
                }
                StmtKind::Use { kind, uses } => {
                    for u in uses {
                        v.ns.add_use(
                            *kind,
                            u.name.name.clone(),
                            u.alias.as_ref().map(|a| &a.name[..]),
                        );
                    }
                }
                StmtKind::GroupUse { kind, prefix, uses } => {
                    for u in uses {
                        v.ns.add_use(
                            kind.unwrap_or(u.kind),
                            concat_names(&prefix.name, &u.name.name),
                            u.alias.as_ref().map(|a| &a.name[..]),
                        );
                    }
                }
                _ => v.visit_stmt(s),
            }
        }
    }
    let mut v = Inner {
        ns: NsCtx::default(),
        known,
        out: Vec::new(),
    };
    walk(stmts, &mut v);
    v.out
}

/// The class statements of a file with the names in effect where each is
/// (its namespace, the imports before it), and whether it is at the top
/// level (`zend_compile_top_stmt`'s, bound early when it can be) or nested
/// in a statement (in a block, a control structure or a function, declared
/// when that runs: never in the class table at compile time).
#[must_use]
pub fn file_classes(stmts: &[Stmt]) -> Vec<(&Stmt, NsCtx, bool)> {
    /// The class statements nested in `s` (a block, a control
    /// structure's bodies, a function's body): declared when the
    /// statement runs (`ZEND_DECLARE_CLASS`), their methods compiled with
    /// the file's.
    fn nested<'a>(s: &'a Stmt, ns: &NsCtx, out: &mut Vec<(&'a Stmt, NsCtx, bool)>) {
        let each = |list: &'a [Stmt], out: &mut Vec<(&'a Stmt, NsCtx, bool)>| {
            for s in list {
                nested(s, ns, out);
            }
        };
        match &s.kind {
            StmtKind::Class(_) => out.push((s, ns.clone(), false)),
            StmtKind::Block(b) => each(b, out),
            StmtKind::If {
                branches,
                else_branch,
                ..
            } => {
                for b in branches {
                    nested(&b.body, ns, out);
                }
                if let Some(e) = else_branch {
                    nested(e, ns, out);
                }
            }
            StmtKind::While { body, .. }
            | StmtKind::DoWhile { body, .. }
            | StmtKind::For { body, .. }
            | StmtKind::Foreach { body, .. } => nested(body, ns, out),
            StmtKind::Declare { body: Some(b), .. } => nested(b, ns, out),
            StmtKind::Switch { cases, .. } => {
                for c in cases {
                    each(&c.body, out);
                }
            }
            StmtKind::Try {
                body,
                catches,
                finally,
            } => {
                each(body, out);
                for c in catches {
                    each(&c.body, out);
                }
                if let Some(f) = finally {
                    each(f, out);
                }
            }
            StmtKind::Function(d) => each(&d.body, out),
            _ => {}
        }
    }
    fn walk<'a>(stmts: &'a [Stmt], ns: &mut NsCtx, out: &mut Vec<(&'a Stmt, NsCtx, bool)>) {
        for s in stmts {
            match &s.kind {
                StmtKind::Class(_) => out.push((s, ns.clone(), true)),
                StmtKind::Namespace { name, body } => {
                    *ns = NsCtx {
                        current: name.as_ref().map(|n| n.name.clone()),
                        ..NsCtx::default()
                    };
                    if let Some(b) = body {
                        walk(b, ns, out);
                        *ns = NsCtx::default();
                    }
                }
                StmtKind::Use { kind, uses } => {
                    for u in uses {
                        ns.add_use(
                            *kind,
                            u.name.name.clone(),
                            u.alias.as_ref().map(|a| &a.name[..]),
                        );
                    }
                }
                StmtKind::GroupUse { kind, prefix, uses } => {
                    for u in uses {
                        ns.add_use(
                            kind.unwrap_or(u.kind),
                            concat_names(&prefix.name, &u.name.name),
                            u.alias.as_ref().map(|a| &a.name[..]),
                        );
                    }
                }
                // (A block at the top level: `zend_compile_top_stmt`.)
                StmtKind::Block(b) => walk(b, ns, out),
                _ => nested(s, ns, out),
            }
        }
    }
    let mut out = Vec::new();
    walk(stmts, &mut NsCtx::default(), &mut out);
    out
}

/// `FC(declarables).ticks` where the statement starting at byte `start`
/// is compiled: N of the last `declare(ticks=N);` before it at the top
/// level of the file or of a namespace block (a `declare(ticks=N) { }`
/// applies inside its block only), 0 when there is none. What the methods
/// of a class declared there are compiled with.
#[must_use]
pub fn file_ticks_at(stmts: &[Stmt], start: u32) -> u32 {
    fn walk(stmts: &[Stmt], start: u32, ticks: &mut u32) -> bool {
        for s in stmts {
            if s.span.start >= start {
                return true;
            }
            match &s.kind {
                StmtKind::Declare { directives, body } => {
                    let mut n = *ticks;
                    for d in directives {
                        if d.name.name.eq_ignore_ascii_case(b"ticks") {
                            if let ExprKind::Int(i) = &d.value.kind {
                                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                                {
                                    n = *i as u32;
                                }
                            }
                        }
                    }
                    match body {
                        None => *ticks = n,
                        Some(b) => {
                            // Inside the block: its N.
                            if b.span.start <= start && start < b.span.end {
                                *ticks = n;
                                return true;
                            }
                        }
                    }
                }
                StmtKind::Namespace { body: Some(b), .. } => {
                    if walk(b, start, ticks) {
                        return true;
                    }
                }
                _ => {}
            }
        }
        false
    }
    let mut ticks = 0;
    walk(stmts, start, &mut ticks);
    ticks
}

/// The functions a file declares at the top level (of the file or of a
/// namespace): lower-case names in their namespaces, parameter counts.
#[must_use]
pub fn file_functions(stmts: &[Stmt]) -> Vec<(ZStr, u32)> {
    fn walk(stmts: &[Stmt], ns: &mut NsCtx, out: &mut Vec<(ZStr, u32)>) {
        for s in stmts {
            match &s.kind {
                #[allow(clippy::cast_possible_truncation)]
                StmtKind::Function(d) => out.push((
                    ZStr::from(
                        ns.prefix_with_ns(&d.name.name)
                            .to_ascii_lowercase()
                            .as_slice(),
                    ),
                    d.params.len() as u32,
                )),
                StmtKind::Namespace { name, body: None } => {
                    ns.current = name.as_ref().map(|n| n.name.clone());
                }
                StmtKind::Namespace {
                    name,
                    body: Some(b),
                } => {
                    let mut inner = NsCtx {
                        current: name.as_ref().map(|n| n.name.clone()),
                        ..NsCtx::default()
                    };
                    walk(b, &mut inner, out);
                }
                // (A block at the top level: `zend_compile_top_stmt`.)
                StmtKind::Block(b) => walk(b, ns, out),
                _ => {}
            }
        }
    }
    let mut out = Vec::new();
    walk(stmts, &mut NsCtx::default(), &mut out);
    out
}

/// `ZEND_INIT_STATIC_METHOD_CALL`'s `extended_value` (its argument count,
/// none here) for the first-class callable of a static method written in
/// a constant expression: the executor then resolves the method as
/// `zend_ast_evaluate` does (`Vm::const_expr_static_fcc`). C has no such
/// op: it evaluates the expression's AST.
///
/// A partial application's call is marked the same way, the bit OR'ed with
/// its argument count (`f(?, 1)`: `2 | CONST_EXPR_FCC`): the executor tests
/// the bit, and the count is `extended_value & !CONST_EXPR_FCC`.
pub(crate) const CONST_EXPR_FCC: u32 = 1 << 31;

/// `ZEND_PARTIAL_USES_VARIADIC_PLACEHOLDER` (`zend_partial.h`): in
/// `ZEND_CALLABLE_CONVERT_PARTIAL`'s `extended_value`, the partial
/// application has a `...` placeholder.
pub const ZEND_PARTIAL_USES_VARIADIC_PLACEHOLDER: u32 = 1 << 0;
/// `ZEND_PARTIAL_CACHEABLE_IN_SHM` (`zend_partial.h`): set by opcache's
/// persistence only, never by the compiler.
pub const ZEND_PARTIAL_CACHEABLE_IN_SHM: u32 = 1 << 1;
/// `ZEND_PARTIAL_FLAGS` (`zend_partial.h`): the flags in
/// `ZEND_CALLABLE_CONVERT_PARTIAL`'s `extended_value`; the rest is the
/// offset of its two cache slots.
pub const ZEND_PARTIAL_FLAGS: u32 =
    ZEND_PARTIAL_USES_VARIADIC_PLACEHOLDER | ZEND_PARTIAL_CACHEABLE_IN_SHM;

/// Whether the callable string `s` names a static method
/// (`zend_compile_dynamic_call`: its last `:` follows another, not at the
/// start).
fn names_static_method(s: &[u8]) -> bool {
    s.iter()
        .rposition(|&b| b == b':')
        .is_some_and(|i| i > 0 && s[i - 1] == b':')
}

/// `zend_func_forbids_dynamic_calls`: internal functions with
/// `ZEND_ACC2_FORBID_DYN_CALLS` that must not be rewritten into direct calls.
fn func_forbids_dynamic_calls(name: &[u8]) -> bool {
    let name = name.strip_prefix(b"\\").unwrap_or(name);
    [
        &b"func_num_args"[..],
        b"func_get_arg",
        b"func_get_args",
        b"get_defined_vars",
        b"extract",
        b"compact",
    ]
    .iter()
    .any(|f| name.eq_ignore_ascii_case(f))
}

/// `zend_is_pipe_optimizable_func_name`.
fn is_pipe_optimizable_func_name(name: &[u8]) -> bool {
    let name = name.strip_prefix(b"\\").unwrap_or(name);
    if name.eq_ignore_ascii_case(b"assert") {
        return false;
    }
    !func_forbids_dynamic_calls(name)
}

impl ZendCompile {
    /// `zend_partial_apply` with the call it gives: `callable` is a call of a
    /// function, a static or an instance method written as a first-class
    /// callable or a partial application with exactly one placeholder (`f(...)`,
    /// `f(?, 1)`, `f(x: ?)`): the same call with `pipe_arg` in the
    /// placeholder's place. `None` for anything else: more than one
    /// placeholder, a variadic placeholder after a named argument, a call
    /// of `assert` by name (whose compile adds a message operand), or a
    /// function that forbids dynamic calls.
    fn pipe_partial_apply(&self, callable: &Expr, pipe_arg: &Expr) -> Option<Expr> {
        use php_parser::ast::{Arg, ArgKind, ArgList, Callee};
        let (ExprKind::Call { args, .. }
        | ExprKind::StaticCall { args, .. }
        | ExprKind::MethodCall {
            args,
            nullsafe: false,
            ..
        }) = &callable.kind
        else {
            return None;
        };
        if !args.is_partial() {
            return None;
        }
        // `zend_is_pipe_optimizable_callable_name`.
        if let ExprKind::Call { callee, .. } = &callable.kind {
            let optimizable = match &**callee {
                Callee::Name(n) => {
                    let (resolved, is_fq) = self.ns.resolve_function_name(n);
                    let mut ok = is_pipe_optimizable_func_name(&resolved);
                    if ok && !is_fq && self.ns.current.is_some() {
                        ok = is_pipe_optimizable_func_name(&n.name);
                    }
                    ok
                }
                Callee::Expr(x) => match &x.kind {
                    ExprKind::String(s) => is_pipe_optimizable_func_name(s),
                    _ => true,
                },
            };
            if !optimizable {
                return None;
            }
        }
        let is_placeholder = |k: &ArgKind| {
            matches!(
                k,
                ArgKind::Placeholder | ArgKind::VariadicPlaceholder | ArgKind::NamedPlaceholder(_)
            )
        };
        let mut first = None;
        let mut uses_named_args = false;
        for (i, a) in args.args.iter().enumerate() {
            if matches!(a.kind, ArgKind::Named { .. } | ArgKind::NamedPlaceholder(_)) {
                uses_named_args = true;
            }
            if is_placeholder(&a.kind) {
                if first.is_some() {
                    return None;
                }
                first = Some(i);
                if a.kind == ArgKind::VariadicPlaceholder && uses_named_args {
                    return None;
                }
            }
        }
        let first = first?;
        let new_args = Box::new(ArgList {
            args: args
                .args
                .iter()
                .enumerate()
                .map(|(i, a)| {
                    if i != first {
                        return a.clone();
                    }
                    let kind = match &a.kind {
                        ArgKind::NamedPlaceholder(name) => ArgKind::Named {
                            name: Box::new(name.clone()),
                            value: pipe_arg.clone(),
                        },
                        _ => ArgKind::Positional(pipe_arg.clone()),
                    };
                    Arg { kind, span: a.span }
                })
                .collect(),
            span: args.span,
        });
        let kind = match &callable.kind {
            ExprKind::Call { callee, .. } => ExprKind::Call {
                callee: callee.clone(),
                args: new_args,
            },
            ExprKind::StaticCall { class, name, .. } => ExprKind::StaticCall {
                class: class.clone(),
                name: name.clone(),
                args: new_args,
            },
            ExprKind::MethodCall { object, name, .. } => ExprKind::MethodCall {
                object: object.clone(),
                name: name.clone(),
                args: new_args,
                nullsafe: false,
            },
            _ => return None,
        };
        Some(Expr::new(kind, callable.span))
    }
}

/// `zend_concat_names`: `a\b`.
pub(crate) fn concat_names(a: &[u8], b: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(a.len() + 1 + b.len());
    v.extend_from_slice(a);
    v.push(b'\\');
    v.extend_from_slice(b);
    v
}

/// `IS_CONSTANT_UNQUALIFIED_IN_NAMESPACE`: `ZEND_FETCH_CONSTANT`'s
/// `op1.num` for an unqualified name in a namespace (the global constant
/// tried second).
pub(crate) const IS_CONSTANT_UNQUALIFIED_IN_NAMESPACE: u32 = 0x800;

/// `ZEND_FETCH_CLASS_STATIC`.
pub(crate) const ZEND_FETCH_CLASS_STATIC: u32 = 3;

/// `ZEND_EXTRA_VALUE`: an integer offset literal whose original string
/// is the next literal.
pub(crate) const ZEND_EXTRA_VALUE: u16 = 1;

/// `zend_handle_numeric_dim`: a constant numeric string offset made an
/// integer, and the string, which [`ZendCompile::numeric_dim_original`]
/// keeps.
fn numeric_dim(n: Znode) -> (Znode, Option<Value>) {
    match n {
        Znode::Const(v) => match v
            .as_str()
            .and_then(|s| php_runtime::numeric::handle_numeric_str(s.as_bytes()))
        {
            Some(i) => (Znode::Const(Value::Int(i)), Some(v)),
            None => (Znode::Const(v), None),
        },
        d => (d, None),
    }
}

/// The source of [`ZendCompile::compile_assign_ref`]: an expression, or a
/// node compiled already (`zend_emit_assign_ref_znode`'s `ZEND_AST_ZNODE`).
enum RefSrc<'a> {
    Expr(&'a Expr),
    Node(Znode),
}

/// The value an assignment stores: an expression, or a node already
/// compiled (`zend_emit_assign_znode`'s `ZEND_AST_ZNODE`).
enum AssignSrc<'a> {
    Expr(&'a Expr),
    Node(Znode),
}

/// `zend_propagate_list_refs`: whether a list has a by-reference element,
/// at any depth.
fn list_has_refs(items: &[Option<php_parser::ast::ArrayItem>]) -> bool {
    items.iter().flatten().any(|i| {
        i.by_ref || matches!(&i.value.kind, ExprKind::Array { items, .. } if list_has_refs(items))
    })
}

/// The line the cursor is on when a list-assign statement's RHS starts
/// compiling: the list's recursively-first element's line.
///
/// `zend_compile_list_assign` never moves the cursor; the elements' fetches
/// stamp it as they compile — a keyed element compiles its key first
/// (`zend_compile_expr` on the key), a nested list recurses without a
/// reset — so the cursor when the RHS starts compiling is the first element
/// that produces a line (its key's line, or a nested list's own recursively
/// first element's line). An empty/leading-sparse list has no line of its
/// own and keeps the cursor it came in with.
fn list_start_line(items: &[Option<php_parser::ast::ArrayItem>]) -> Option<u32> {
    for i in items.iter().flatten() {
        if let Some(k) = &i.key {
            return Some(k.span.line);
        }
        if let ExprKind::Array { items: inner, .. } = &i.value.kind {
            if let Some(l) = list_start_line(inner) {
                return Some(l);
            }
        }
        return Some(i.value.span.line);
    }
    None
}

/// `zend_verify_list_assign_target` and `zend_compile_list_assign`'s
/// compile errors (an empty list, empty or spread entries, keyed and
/// unkeyed entries mixed, `array()` or a mix of `[]` and `list()`
/// nested): the old compiler reports them first, so here they only
/// refuse.
fn verify_list_targets(
    items: &[Option<php_parser::ast::ArrayItem>],
    syntax: php_parser::ast::ArraySyntax,
) -> R<()> {
    use php_parser::ast::ArraySyntax;
    let keyed = items.iter().flatten().any(|i| i.key.is_some());
    if items.iter().flatten().next().is_none() {
        return Err(unsup());
    }
    for i in items {
        let Some(i) = i else {
            if keyed {
                return Err(unsup());
            }
            continue;
        };
        if i.unpack || i.key.is_some() != keyed {
            return Err(unsup());
        }
        if let ExprKind::Array { syntax: s, .. } = &i.value.kind {
            if *s == ArraySyntax::Long || *s != syntax {
                return Err(unsup());
            }
        }
    }
    Ok(())
}

/// `zend_compile_args`' in-order named arguments: each `name: expr` at
/// the position of the parameter of that name (`zend_get_arg_num` equal to
/// the arguments so far plus one) as a positional argument; `None` when one
/// is out of order or unknown (the run-time handling, not ported yet).
fn in_order_named(
    args: &php_parser::ast::ArgList,
    names: &[ZStr],
) -> Option<php_parser::ast::ArgList> {
    use php_parser::ast::{Arg, ArgKind};
    let mut out = Vec::with_capacity(args.args.len());
    for (i, a) in args.args.iter().enumerate() {
        match &a.kind {
            ArgKind::Positional(_) => out.push(a.clone()),
            ArgKind::Named { name, value }
                if names.get(i).is_some_and(|n| n.as_bytes() == &name.name[..]) =>
            {
                out.push(Arg {
                    kind: ArgKind::Positional(value.clone()),
                    span: a.span,
                });
            }
            _ => return None,
        }
    }
    Some(php_parser::ast::ArgList {
        args: out,
        span: args.span,
    })
}

/// `ZEND_RETURNS_FUNCTION`: a `ZEND_RETURN_BY_REF` of a call's result.
const ZEND_RETURNS_FUNCTION: u32 = 1;
/// `ZEND_RETURNS_VALUE`: a `ZEND_RETURN_BY_REF` of a value.
const ZEND_RETURNS_VALUE: u32 = 2;
/// `ZEND_FCALL_MAY_HAVE_EXTRA_NAMED_PARAMS`.
const ZEND_FCALL_MAY_HAVE_EXTRA_NAMED_PARAMS: u32 = 1;
/// `ZEND_FETCH_DIM_REF`: a `ZEND_FETCH_DIM_W` whose element is then taken
/// by reference.
const ZEND_FETCH_DIM_REF: u32 = 1;
/// Marks an op's cache slot as one of the kept slots, whose offsets are
/// counted apart ([`ZendCompile::alloc_kept_slots`]).
const KEPT_SLOT: u32 = 1 << 31;

/// Where op `o` has the offset of its cache slots, when it is one that may
/// have kept ones. (An `OP_DATA` has those of its `ZEND_ASSIGN_OBJ_OP`.)
fn kept_slot_of(o: &mut ZendOp) -> Option<&mut u32> {
    match o.opcode {
        op::INIT_METHOD_CALL | op::INIT_FCALL | op::INIT_STATIC_METHOD_CALL => Some(&mut o.result),
        op::INIT_FCALL_BY_NAME | op::INIT_NS_FCALL_BY_NAME => Some(&mut o.op1),
        op::NEW => Some(&mut o.op2),
        op::FETCH_OBJ_R
        | op::FETCH_OBJ_W
        | op::FETCH_OBJ_RW
        | op::FETCH_OBJ_IS
        | op::FETCH_OBJ_FUNC_ARG
        | op::FETCH_OBJ_UNSET
        | op::ASSIGN_OBJ
        | op::ASSIGN_OBJ_REF
        | op::UNSET_OBJ
        | op::ISSET_ISEMPTY_PROP_OBJ
        | op::PRE_INC_OBJ
        | op::PRE_DEC_OBJ
        | op::POST_INC_OBJ
        | op::POST_DEC_OBJ
        | op::OP_DATA
        | op::RECV
        | op::RECV_VARIADIC
        | op::INSTANCEOF
        | op::CATCH
        | op::FETCH_CLASS_CONSTANT
        | op::FETCH_STATIC_PROP_R
        | op::FETCH_STATIC_PROP_W
        | op::FETCH_STATIC_PROP_RW
        | op::FETCH_STATIC_PROP_IS
        | op::FETCH_STATIC_PROP_FUNC_ARG
        | op::FETCH_STATIC_PROP_UNSET
        | op::ASSIGN_STATIC_PROP
        | op::ASSIGN_STATIC_PROP_REF
        | op::UNSET_STATIC_PROP
        | op::ISSET_ISEMPTY_STATIC_PROP
        | op::PRE_INC_STATIC_PROP
        | op::PRE_DEC_STATIC_PROP
        | op::POST_INC_STATIC_PROP
        | op::POST_DEC_STATIC_PROP => Some(&mut o.extended_value),
        _ => None,
    }
}

/// `ZEND_FETCH_REF`: a `ZEND_FETCH_OBJ_*` whose property is then taken
/// by reference (a typed one's reference gets its type source).
const ZEND_FETCH_REF: u32 = 1;
/// `ZEND_FETCH_DIM_WRITE`: a `ZEND_FETCH_OBJ_W` whose property is then
/// written as an array (`zend_handle_fetch_obj_flags`).
const ZEND_FETCH_DIM_WRITE: u32 = 2;
/// `ZEND_FETCH_DIM_OBJ`: a `ZEND_FETCH_DIM_W` whose element is then used
/// as an object.
const ZEND_FETCH_DIM_OBJ: u32 = 3;
/// [`ZendCompile::delayed_compile_var_w`]'s modes: `BP_VAR_W`,
/// `BP_VAR_RW`, `BP_VAR_FUNC_ARG`.
const FETCH_W: u8 = 0;
/// `BP_VAR_RW`.
const FETCH_RW: u8 = 1;
/// `BP_VAR_FUNC_ARG`.
const FETCH_FUNC_ARG: u8 = 2;
/// `BP_VAR_UNSET`.
const FETCH_UNSET: u8 = 3;
/// `ZEND_FETCH_CLASS_SELF`.
const ZEND_FETCH_CLASS_SELF: u32 = 1;
/// `ZEND_FETCH_CLASS_PARENT`.
const ZEND_FETCH_CLASS_PARENT: u32 = 2;
/// `ZEND_FETCH_CLASS_EXCEPTION`.
const ZEND_FETCH_CLASS_EXCEPTION: u32 = 0x0200;
/// `ZEND_FETCH_CLASS_NO_AUTOLOAD`.
const ZEND_FETCH_CLASS_NO_AUTOLOAD: u32 = 0x80;
/// `ZEND_FETCH_CLASS_SILENT`: a missing class is no error (`NULL`).
const ZEND_FETCH_CLASS_SILENT: u32 = 0x0100;
/// `ZEND_MEMOIZE_COMPILE`.
const MEMOIZE_COMPILE: u8 = 1;
/// `ZEND_MEMOIZE_FETCH`.
const MEMOIZE_FETCH: u8 = 2;
/// `ZEND_FETCH_DIM_INCDEC`: the `ZEND_FETCH_DIM_RW` of an element then
/// incremented or decremented.
const ZEND_FETCH_DIM_INCDEC: u32 = 4;

/// A class operand as `zend_compile_class_ref` makes it.
#[derive(Debug)]
enum ClassNode {
    /// A resolved class name (a literal and its lower case).
    Name(Vec<u8>),
    /// `ZEND_FETCH_CLASS_SELF`/`_PARENT`/`_STATIC`.
    Fetch(u32),
    /// The `ZEND_FETCH_CLASS` result.
    Var(u32),
}

/// A static property fetch delayed by `zend_delayed_emit_op`.
#[derive(Debug)]
struct DelayedStaticProp {
    class: ClassNode,
    name: ZStr,
    /// The name's operand when it is not a literal (`A::$$name`).
    name_node: Option<Znode>,
    /// The line the op is stamped with: the one its name's compile left
    /// (`zend_delayed_emit_op` / `zend_emit_op` right after
    /// `zend_compile_expr(&prop_node, prop_ast)`).
    line: u32,
}

/// A fetch for writing delayed by `zend_delayed_emit_op`.
#[derive(Debug)]
struct DelayedW {
    opcode: u8,
    op1: Znode,
    op2: Znode,
    /// A numeric string offset's original (`zend_handle_numeric_dim`).
    orig: Option<Value>,
    result: u32,
    line: u32,
    ext: u32,
    /// A static property's fetch (`op1` its name): its class operand.
    sprop: Option<ClassNode>,
}

/// `zend_delayed_compile_dim`'s marking of the `ZEND_FETCH_OBJ_W` or
/// `ZEND_FETCH_STATIC_PROP_W` that produced its container `var`
/// (`ZEND_FETCH_DIM_WRITE`).
fn mark_fetch_for_dim_write(delayed: &mut [DelayedW], var: &Znode) {
    if let (Some(d), Znode::Var(v)) = (delayed.last_mut(), var) {
        if d.result == *v && matches!(d.opcode, op::FETCH_OBJ_W | op::FETCH_STATIC_PROP_W) {
            d.ext |= ZEND_FETCH_DIM_WRITE;
        }
    }
}

/// `zend_compile_var(..., by_ref = 1)`'s marking of its last fetch: an
/// element's `ZEND_FETCH_DIM_REF`, a property's `ZEND_FETCH_REF` (a global
/// fetched by name is not marked).
fn mark_fetch_by_ref(delayed: &mut [DelayedW]) {
    if let Some(d) = delayed.last_mut() {
        match d.opcode {
            op::FETCH_OBJ_W | op::FETCH_STATIC_PROP_W => d.ext |= ZEND_FETCH_REF,
            op::FETCH_DIM_W => d.ext = ZEND_FETCH_DIM_REF,
            _ => {}
        }
    }
}

/// `zend_is_assign_to_self`'s walk: the variable at the root of a chain of
/// `[dim]`, `->name` and `::$name` (`zend_is_variable`), if a named one.
fn root_var_name(mut e: &Expr) -> Option<&[u8]> {
    loop {
        match &e.kind {
            ExprKind::Dim { base, .. } => e = base,
            ExprKind::Prop { object, .. } => e = object,
            ExprKind::Var(VarName::Name(n)) => return Some(&n.name),
            _ => return None,
        }
    }
}

/// A plain variable name that is a compiled variable (`zend_try_compile_cv`:
/// not `$this`, not an auto-global).
/// `ZEND_FETCH_GLOBAL`.
const ZEND_FETCH_GLOBAL: u32 = 1 << 1;
/// `ZEND_FETCH_LOCAL`: a variable fetched by name in the frame's symbol
/// table.
const ZEND_FETCH_LOCAL: u32 = 1 << 2;
/// `ZEND_FETCH_GLOBAL_LOCK`: `global $$name`'s fetch of the global, which
/// leaves its name operand to the next op.
const ZEND_FETCH_GLOBAL_LOCK: u32 = 1 << 3;

/// `find_frameless_function_info`: the offset in `zend_flf_functions` of
/// internal function `lc`'s first frameless form that takes `num_args`
/// arguments (its arity not below them, its required ones not above, a
/// variadic one's arity exactly them).
fn frameless_offset(lc: &[u8], info: &Internal, num_args: u32) -> Option<u32> {
    crate::zend_execute::FLF_FUNCTIONS
        .iter()
        .position(|&(n, arity)| {
            n.as_bytes() == lc
                && u32::from(arity) >= num_args
                && info.required <= num_args
                && (!info.variadic || u32::from(arity) == num_args)
        })
        .and_then(|i| u32::try_from(i).ok())
}

/// `zend_is_auto_global`: a superglobal other than `$GLOBALS` (which
/// `ZEND_FETCH_GLOBALS` reads whole).
fn is_auto_global(name: &[u8]) -> bool {
    name != b"GLOBALS" && name.first() == Some(&b'_') && crate::auto_globals::note_compiled(name)
}

/// `is_globals_fetch`: `$GLOBALS` itself.
fn is_globals_fetch(e: &Expr) -> bool {
    matches!(&e.kind, ExprKind::Var(VarName::Name(n)) if &*n.name == b"GLOBALS")
}

/// `is_global_var_fetch`: `$GLOBALS[...]`, a global variable by name.
fn is_global_var_fetch(e: &Expr) -> bool {
    matches!(&e.kind, ExprKind::Dim { base, .. } if is_globals_fetch(base))
}

/// A variable fetched by name (`zend_compile_simple_var_no_cv`): an auto
/// global named as a plain variable (`$_SERVER`, ...), or a variable
/// variable (`$$name`).
fn is_var_by_name(e: &Expr) -> bool {
    matches!(&e.kind, ExprKind::Var(v) if var_by_name(v))
}

/// [`is_var_by_name`] of a variable's name.
fn var_by_name(v: &VarName) -> bool {
    match v {
        VarName::Name(n) => is_auto_global(&n.name),
        VarName::Expr(_) => true,
    }
}

/// The fetch of a variable by name for each of
/// [`ZendCompile::delayed_compile_var_w`]'s modes (`ZEND_FETCH_R` made
/// `ZEND_FETCH_W`, `_RW`, `_FUNC_ARG`, `_UNSET` by
/// `zend_adjust_for_fetch_type`).
const VAR_FETCH_W_OPS: [u8; 4] = [
    op::FETCH_W,
    op::FETCH_RW,
    op::FETCH_FUNC_ARG,
    op::FETCH_UNSET,
];

/// `parent::$prop::get()` / `parent::$prop::set()` recognized
/// (`zend_compile_parent_property_hook_call`'s pattern): the property's
/// name and whether the hook is `set`.
fn parent_hook_call_of(class: &php_parser::ast::ClassRef, method: &[u8]) -> Option<(ZStr, bool)> {
    let php_parser::ast::ClassRef::Expr(e) = class else {
        return None;
    };
    let ExprKind::StaticProp {
        class,
        name: prop,
        parenthesized: false,
    } = &e.kind
    else {
        return None;
    };
    let set = method.eq_ignore_ascii_case(b"set");
    if !matches!(&**class, php_parser::ast::ClassRef::Name(n) if n.is_special("parent"))
        || !(set || method.eq_ignore_ascii_case(b"get"))
    {
        return None;
    }
    let prop_name = match prop {
        VarName::Name(prop) => ZStr::from(&prop.name[..]),
        VarName::Expr(expr) => match &expr.kind {
            ExprKind::Int(i) => ZStr::from(i.to_string()),
            ExprKind::Float(f) => Value::Float(*f)
                .to_zstr(&mut php_runtime::CollectingContext::new())
                .ok()?,
            ExprKind::String(s) => ZStr::from(&s[..]),
            _ => return None,
        },
    };
    Some((prop_name, set))
}

/// A property hook as the method it compiles to
/// (`zend_compile_property_hooks`): `$prop::get` or `$prop::set`; `set`'s
/// parameter `$value` of the property's type when it declares none; a
/// `=> expr` body `return expr;` (`get`) or `$this->prop = expr;` (`set`);
/// the return type the property's (`get`) or `void` (`set`). `None` for a
/// hook with no body.
#[must_use]
pub fn hook_as_method(
    prop: &[u8],
    ty: Option<&php_parser::ast::Type>,
    h: &php_parser::ast::PropertyHook,
) -> Option<php_parser::ast::MethodDecl> {
    use php_parser::ast;
    let is_get = h.name.name.eq_ignore_ascii_case(b"get");
    if !is_get && !h.name.name.eq_ignore_ascii_case(b"set") {
        return None;
    }
    let body = match &h.body {
        ast::HookBody::None => return None,
        ast::HookBody::Block(b) => b.clone(),
        ast::HookBody::Expr(e) if is_get => vec![Stmt {
            kind: StmtKind::Return(Some((**e).clone())),
            span: e.span,
        }],
        ast::HookBody::Expr(e) => {
            let sp = e.span;
            let this = Expr::new(
                ExprKind::Var(VarName::Name(ast::Ident::new(b"this".to_vec(), sp))),
                sp,
            );
            let target = Expr::new(
                ExprKind::Prop {
                    object: Box::new(this),
                    name: ast::MemberName::Ident(ast::Ident::new(prop.to_vec(), sp)),
                    nullsafe: false,
                },
                sp,
            );
            vec![Stmt {
                kind: StmtKind::Expr(Expr::new(
                    ExprKind::Assign {
                        target: Box::new(target),
                        value: e.clone(),
                    },
                    sp,
                )),
                span: sp,
            }]
        }
    };
    let params = match (&h.params, is_get) {
        (_, true) => Vec::new(),
        (Some(ps), false) => ps.clone(),
        (None, false) => vec![ast::Param {
            attributes: Vec::new(),
            modifiers: ast::Modifiers::NONE,
            ty: ty.cloned(),
            by_ref: false,
            variadic: false,
            name: ast::Ident::new(b"value".to_vec(), h.span),
            default: None,
            doc_comment: None,
            hooks: None,
            span: h.span,
        }],
    };
    let return_type = if is_get {
        ty.cloned()
    } else {
        Some(ast::Type {
            kind: ast::TypeKind::Named(ast::Name {
                kind: ast::NameKind::Unqualified,
                name: b"void".to_vec(),
                span: h.span,
            }),
            span: h.span,
        })
    };
    let mut name = b"$".to_vec();
    name.extend_from_slice(prop);
    name.extend_from_slice(if is_get { b"::get" } else { b"::set" });
    Some(ast::MethodDecl {
        attributes: Vec::new(),
        modifiers: ast::Modifiers::NONE,
        by_ref: h.by_ref,
        name: ast::Ident::new(name, h.span),
        params,
        return_type,
        body: Some(body),
        doc_comment: None,
        is_generator: h.is_generator,
        span: h.span,
        end_line: h.end_line,
    })
}

/// A delayed fetch of a read chain: its opcode, container, key, whether
/// it gets cache slots, its result, line and a numeric string key's
/// original.
type ChainFetch = (u8, Znode, Znode, bool, u32, u32, Option<Value>);

/// `zend_ast_is_short_circuited`: whether a chain of elements, properties
/// and calls (`$o?->p['x']`, `$o?->m()->q`) holds a nullsafe link, which
/// may skip the rest of it.
fn ast_is_short_circuited(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Dim { base: inner, .. }
        | ExprKind::Prop {
            object: inner,
            nullsafe: false,
            ..
        }
        | ExprKind::MethodCall {
            object: inner,
            nullsafe: false,
            ..
        } => ast_is_short_circuited(inner),
        ExprKind::StaticProp { class, .. } | ExprKind::StaticCall { class, .. } => {
            matches!(&**class, php_parser::ast::ClassRef::Expr(inner) if ast_is_short_circuited(inner))
        }
        ExprKind::Prop { nullsafe: true, .. } | ExprKind::MethodCall { nullsafe: true, .. } => true,
        _ => false,
    }
}

/// `zend_ast_kind_is_short_circuited`: the kinds a nullsafe chain is made
/// of.
fn is_short_circuited_kind(e: &Expr) -> bool {
    matches!(
        e.kind,
        ExprKind::Dim { .. }
            | ExprKind::Prop { .. }
            | ExprKind::StaticProp { .. }
            | ExprKind::MethodCall { .. }
            | ExprKind::StaticCall { .. }
    )
}

fn is_simple_cv(name: &[u8]) -> bool {
    !matches!(
        name,
        b"this"
            | b"GLOBALS"
            | b"_GET"
            | b"_POST"
            | b"_COOKIE"
            | b"_SERVER"
            | b"_ENV"
            | b"_REQUEST"
            | b"_FILES"
            | b"_SESSION"
    )
}

/// `convert_to_string` on a compile-time constant, for the kinds whose
/// conversion cannot fail or warn here (a string, an integer, `null`,
/// a boolean); `None` for the rest.
fn const_to_zstr(v: &Value) -> Option<ZStr> {
    use php_runtime::Kind;
    match v.kind() {
        Kind::Str(s) => Some(s.clone()),
        Kind::Int(n) => Some(ZStr::from(n.to_string().as_bytes())),
        Kind::Null | Kind::Bool(false) => Some(ZStr::empty()),
        Kind::Bool(true) => Some(ZStr::from(&b"1"[..])),
        // The rest, an array among them: `convert_to_string` of an array
        // emits a compile-time "Array to string conversion" warning.
        _ => None,
    }
}

/// `zend_ast_get_lineno` of a call's `ZEND_AST_ARG_LIST`: its first
/// argument's line (a named argument's name's); the line being compiled for
/// an empty list, which then sends nothing.
fn arg_list_line(args: &php_parser::ast::ArgList) -> u32 {
    use php_parser::ast::ArgKind;
    args.args.first().map_or(args.span.line, |a| match &a.kind {
        ArgKind::Positional(e) | ArgKind::Unpack(e) => e.span.line,
        ArgKind::Named { name, .. } => name.span.line,
        _ => a.span.line,
    })
}

/// The line of an explicit `use` variable of a closure (`None` for an arrow
/// function, whose bindings are implicit).
fn lambda_use_line(ast: LambdaAst<'_>, i: usize) -> Option<u32> {
    match ast {
        LambdaAst::Closure(c) => c.uses.get(i).map(|u| u.name.span.line),
        LambdaAst::Arrow(_) => None,
    }
}

/// `decl->end_lineno` of a closure or an arrow function.
fn lambda_end_line(ast: LambdaAst<'_>) -> u32 {
    match ast {
        LambdaAst::Closure(c) => c.end_line,
        LambdaAst::Arrow(a) => a.body.span.line,
    }
}

/// The declaration of a closure being compiled.
#[derive(Clone, Copy)]
enum LambdaAst<'a> {
    /// `function () use (...) { ... }`.
    Closure(&'a php_parser::ast::Closure),
    /// `fn () => ...`.
    Arrow(&'a php_parser::ast::ArrowFn),
}

/// The key under which a closure's compiled body is kept among a
/// compiler's functions: its declaration's index (never a function's name).
#[must_use]
pub fn closure_key(idx: u32) -> ZStr {
    ZStr::from(format!("\0closure#{idx}"))
}

/// The declaration index of a [`closure_key`], `None` for a function's
/// name.
#[must_use]
pub fn closure_key_index(key: &ZStr) -> Option<u32> {
    key.as_bytes()
        .strip_prefix(b"\0closure#")
        .and_then(|d| std::str::from_utf8(d).ok()?.parse().ok())
}

#[cfg(test)]
#[path = "decl_oracle_tests.rs"]
mod decl_oracle_tests;

/// The locals of a function body whose value an interpolation can take at
/// compile time, as opcache's SCCP finds it (`"/$re/x"` after
/// `$re = '...';` becomes one interned literal, so `preg_*()` find their
/// compiled pattern without hashing and comparing a fresh string): a local
/// assigned a string literal by a statement of the body itself (not
/// nested: it runs before every later one, there being no `goto`), and
/// otherwise only ever read as `"$v"` / `"{$v}"` in later statements.
/// Anything that could reach a local another way (`$$`, `extract()`,
/// `include`/`eval`, `global`, `static`, a closure's `use`, a parameter or
/// `catch` of that name) keeps it out; so does any other mention.
///
/// Only the body's own statements are looked at for such assignments first
/// (most bodies have none, and are compiled every request without an
/// opcode cache); one walk then counts the mentions of their names alone.
fn folded_locals(params: &[php_parser::ast::Param], body: &[Stmt]) -> Vec<(Box<[u8]>, Vec<u8>)> {
    use php_parser::ast::{Callee, InterpPart, InterpSyntax};
    use php_parser::visit::{walk_expr, walk_stmt, Visitor};
    /// The name of a `"$v"` / `"{$v}"` part.
    fn interp_name(p: &InterpPart) -> Option<&[u8]> {
        match p {
            InterpPart::Expr {
                expr:
                    Expr {
                        kind: ExprKind::Var(VarName::Name(n)),
                        ..
                    },
                syntax: InterpSyntax::Simple | InterpSyntax::Braced,
            } => Some(&n.name),
            _ => None,
        }
    }
    /// The walk's count for a candidate: (the name, all
    /// mentions, those in interpolations, the top-level statement of the
    /// first mention, kept out).
    type Use = (Box<[u8]>, usize, usize, usize, bool);
    struct Uses {
        names: Vec<Use>,
        top: usize,
        dynamic: bool,
    }
    impl Uses {
        fn entry(&mut self, n: &[u8]) -> Option<&mut Use> {
            self.names.iter_mut().find(|e| *e.0 == *n)
        }
        fn mention(&mut self, n: &[u8]) {
            let top = self.top;
            if let Some(e) = self.entry(n) {
                if e.1 == 0 {
                    e.3 = top;
                }
                e.1 += 1;
            }
        }
        fn keep_out(&mut self, n: &[u8]) {
            if let Some(e) = self.entry(n) {
                e.4 = true;
            }
        }
    }
    impl Visitor for Uses {
        fn visit_stmt(&mut self, s: &Stmt) {
            match &s.kind {
                StmtKind::Goto(_) | StmtKind::Label(_) => self.dynamic = true,
                StmtKind::Static(vars) => {
                    for v in vars {
                        self.keep_out(&v.name.name);
                    }
                }
                StmtKind::Try { catches, .. } => {
                    for v in catches.iter().filter_map(|c| c.var.as_ref()) {
                        self.keep_out(&v.name);
                    }
                }
                _ => {}
            }
            walk_stmt(self, s);
        }
        fn visit_expr(&mut self, e: &Expr) {
            match &e.kind {
                ExprKind::Var(VarName::Name(n)) => self.mention(&n.name),
                ExprKind::Var(VarName::Expr(_)) | ExprKind::Include { .. } => self.dynamic = true,
                ExprKind::Call { callee, .. } => {
                    if let Callee::Name(n) = &**callee {
                        let last = n.name.rsplit(|&b| b == b'\\').next().unwrap_or(&[]);
                        if [
                            &b"extract"[..],
                            b"parse_str",
                            b"mb_parse_str",
                            b"get_defined_vars",
                        ]
                        .iter()
                        .any(|f| last.eq_ignore_ascii_case(f))
                        {
                            self.dynamic = true;
                        }
                    }
                }
                ExprKind::Closure(c) => {
                    for u in &c.uses {
                        self.keep_out(&u.name.name);
                    }
                }
                ExprKind::Interpolated(parts) => {
                    for n in parts.iter().filter_map(interp_name) {
                        if let Some(e) = self.entry(n) {
                            e.2 += 1;
                        }
                    }
                }
                _ => {}
            }
            walk_expr(self, e);
        }
        fn visit_param(&mut self, p: &php_parser::ast::Param) {
            self.keep_out(&p.name.name);
            php_parser::visit::walk_param(self, p);
        }
    }
    // The candidates: `$v = '...';` statements of the body itself.
    let mut cands: Vec<(usize, &[u8], &Vec<u8>)> = Vec::new();
    for (i, s) in body.iter().enumerate() {
        let StmtKind::Expr(Expr {
            kind: ExprKind::Assign { target, value },
            ..
        }) = &s.kind
        else {
            continue;
        };
        let (ExprKind::Var(VarName::Name(n)), ExprKind::String(v)) = (&target.kind, &value.kind)
        else {
            continue;
        };
        let name: &[u8] = &n.name;
        if params.iter().any(|p| *p.name.name == *name)
            || matches!(
                name,
                b"this"
                    | b"GLOBALS"
                    | b"_GET"
                    | b"_POST"
                    | b"_COOKIE"
                    | b"_FILES"
                    | b"_SERVER"
                    | b"_ENV"
                    | b"_REQUEST"
                    | b"_SESSION"
            )
            || cands.iter().any(|(_, o, _)| *o == name)
        {
            continue;
        }
        cands.push((i, name, v));
    }
    if cands.is_empty() {
        return Vec::new();
    }
    let mut uses = Uses {
        names: cands
            .iter()
            .map(|(_, n, _)| (Box::from(*n), 0, 0, 0, false))
            .collect(),
        top: 0,
        dynamic: false,
    };
    for (i, s) in body.iter().enumerate() {
        uses.top = i;
        uses.visit_stmt(s);
    }
    if uses.dynamic {
        return Vec::new();
    }
    // The assignment is the first mention (every read comes after it) and
    // the only one besides the interpolations, of which there is one.
    cands
        .iter()
        .zip(&uses.names)
        .filter(|((i, _, _), (_, total, interp, at, out_of_it))| {
            !out_of_it && at == i && *interp > 0 && *total == interp + 1
        })
        .map(|((_, n, v), _)| (Box::from(*n), (*v).clone()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vm_stack::{ExecuteData, VmStack, CALL_FRAME_SLOT};
    use crate::zend_execute::{execute_ex, set_handlers, OpArray};
    use crate::zend_opcode::{pass_two, PassTwo};

    fn compile(src: &str) -> R<ZendCompile> {
        let p = php_parser::parse(src.as_bytes(), &php_parser::ParseOptions::default())
            .expect("parses");
        ZendCompile::compile_script(&p.statements)
    }

    /// Compiles `src` to C's ops and runs them, returning the script's
    /// return value.
    fn run(src: &str) -> Value {
        let c = compile(src).expect("compiles to C's ops");
        let last_var = u32::try_from(c.vars.len()).expect("vars");
        let block = pass_two(
            c.ops,
            c.literals,
            PassTwo {
                last_var,
                generator: false,
                ..PassTwo::default()
            },
        );
        // SAFETY: the block's ops are written only through this view.
        let ops = unsafe {
            std::slice::from_raw_parts_mut(block.ops().as_ptr().cast_mut(), block.ops().len())
        };
        assert!(set_handlers(ops));
        let first = ops.as_ptr();
        let oa = OpArray {
            ty: crate::zend_execute::ZEND_USER_FUNCTION,
            cache_epoch: std::cell::Cell::new(0),
            kept_from: std::cell::Cell::new(crate::zend_execute::NO_KEPT),
            try_catch: crate::few::Few::new(),
            live_range: crate::few::Few::new(),
            decls: None,
            scope_lc: None,
            static_variables: crate::few::Few::new(),
            statics_of: std::ptr::null(),
            fn_flags: 0,
            ref_args: 0,
            arg_info: crate::few::Few::default(),
            has_type_hints: false,
            return_type: None,
            strict_types: false,
            returns_ref: false,
            code_scope: std::cell::Cell::new(crate::zend_execute::CODE_SCOPE_OPEN),
            return_mask: 0,
            closure_data: std::ptr::null(),
            closure_obj: 0,
            lambdas: std::cell::Cell::new(std::ptr::null()),
            scope_ptr: std::cell::Cell::new(0),
            block,
            vars: c.vars.into(),
            last_var,
            t: c.t,
            filename: ZStr::from("t.php"),
            function_name: ZStr::empty(),
            num_args: 0,
            required_num_args: 0,
            cache: crate::run_time_cache::RunTimeCache::default(),
        };
        let mut vm = crate::Vm::new(&crate::VmOptions::default(), Box::new(std::io::sink()));
        let mut stack = VmStack::new();
        let n = (last_var + c.t) as usize;
        let ex = stack.push_call_frame(
            CALL_FRAME_SLOT + n,
            crate::vm_stack::call_info::TOP | crate::vm_stack::call_info::CODE,
            std::ptr::from_ref(&oa).cast(),
            0,
            0,
        );
        let mut ret = Value::UNDEF;
        // SAFETY: the frame's slots are initialised before any op runs.
        unsafe {
            for i in 0..n {
                std::ptr::write(ExecuteData::var_num(ex, i), Value::UNDEF);
            }
            (*ex).opline = first.cast();
            (*ex).return_value = &raw mut ret;
            execute_ex(&mut vm, ex).expect("runs");
            for i in 0..last_var as usize {
                drop(std::ptr::read(ExecuteData::var_num(ex, i)));
            }
            stack.free_call_frame(ex);
        }
        ret
    }

    #[test]
    fn a_while_loop_compiles_to_cs_ops() {
        let c = compile("<?php $s = 0; $i = 0; while ($i < 10) { $s = $s + $i; ++$i; } return $s;")
            .expect("compiles");
        let names: Vec<u8> = c.ops.iter().map(|o| o.opcode).collect();
        // As `php -d opcache.opt_debug_level=0x10000` lists it (before the
        // optimizer).
        assert_eq!(
            names,
            vec![
                op::ASSIGN,
                op::ASSIGN,
                op::JMP,
                op::ADD,
                op::ASSIGN,
                op::PRE_INC,
                op::IS_SMALLER,
                op::JMPNZ,
                op::RETURN,
                op::RETURN,
            ]
        );
        // The statements' results are not made, but their temporaries are
        // numbered as C numbers them: `T4 = ADD`, `T7 = IS_SMALLER` past the
        // two variables, six temporaries in all (`tmps=6`).
        assert_eq!(c.ops[0].result_type, IS_UNUSED);
        assert_eq!(c.ops[5].result_type, IS_UNUSED);
        assert_eq!(c.ops[3].result, 2);
        assert_eq!(c.ops[6].result, 5);
        assert_eq!(c.t, 6);
    }

    #[test]
    fn a_while_loop_runs_on_cs_ops() {
        let r = run("<?php $s = 0; $i = 0; while ($i < 10) { $s = $s + $i; ++$i; } return $s;");
        assert_eq!(r.as_int(), Some(45));
    }

    #[test]
    fn for_and_if_compile_as_c_compiles_them() {
        let c = compile(
            "<?php $t = 0; for ($i = 0; $i < 20; ++$i) { if ($i < 5) { $t = $t + 1; } \
             elseif ($i == 7) { $t = $t * 3; } else { $t = $t - 1; } } \
             if ($t > 3) { echo \"gt\"; }",
        )
        .expect("compiles");
        // opcache's dump before the optimizer (`opt_debug_level=0x10000`).
        let expect: [(u8, Option<u32>); 22] = [
            (op::ASSIGN, None),
            (op::ASSIGN, None),
            (op::JMP, Some(16)),
            (op::IS_SMALLER, None),
            (op::JMPZ, Some(8)),
            (op::ADD, None),
            (op::ASSIGN, None),
            (op::JMP, Some(15)),
            (op::IS_EQUAL, None),
            (op::JMPZ, Some(13)),
            (op::MUL, None),
            (op::ASSIGN, None),
            (op::JMP, Some(15)),
            (op::SUB, None),
            (op::ASSIGN, None),
            (op::PRE_INC, None),
            (op::IS_SMALLER, None),
            (op::JMPNZ, Some(3)),
            (op::IS_SMALLER, None),
            (op::JMPZ, Some(21)),
            (op::ECHO, None),
            (op::RETURN, None),
        ];
        assert_eq!(c.ops.len(), expect.len());
        for (i, (o, (opcode, target))) in c.ops.iter().zip(expect).enumerate() {
            assert_eq!(o.opcode, opcode, "op {i}");
            if let Some(t) = target {
                let got = if o.opcode == op::JMP { o.op1 } else { o.op2 };
                assert_eq!(got, t, "op {i}'s target");
            }
        }
        // `T4`, `T5`, `T7`, `T8`, `T10`, `T13`, `T14` past the two variables;
        // thirteen temporaries in all; `$t > 3` as `3 < $t`.
        let results: Vec<u32> = [3, 5, 8, 10, 13, 16, 18]
            .iter()
            .map(|&i| c.ops[i].result)
            .collect();
        assert_eq!(results, vec![2, 3, 5, 6, 8, 11, 12]);
        assert_eq!(c.t, 13);
        assert_eq!(c.ops[18].op1_type, IS_CONST);
        assert_eq!(c.ops[18].op2_type, IS_CV);
    }

    #[test]
    fn echo_compiles_as_c_compiles_it() {
        // `echo "a", 1, "";`: an `ECHO` each, the literals as written
        // (`zend_compile_echo`; only opcache's optimizer converts or drops
        // them).
        let c = compile("<?php echo \"a\", 1, \"\";").expect("compiles");
        let echoes: Vec<_> = c.ops.iter().filter(|o| o.opcode == op::ECHO).collect();
        assert_eq!(echoes.len(), 3);
        assert_eq!(c.literals[1].as_int(), Some(1));
    }

    #[test]
    fn what_is_not_ported_is_unsupported() {
        // `new A(?)`: refused (the declarations compiler raises "Cannot
        // create Closure for new expression" before this compile).
        assert!(compile("<?php new A(?);").is_err());
        // Ported since: a nullsafe read, a static property bound by
        // reference.
        assert!(compile("<?php $a?->b;").is_ok());
        assert!(compile("<?php A::$p =& $v;").is_ok());
    }

    /// The string literal `op1` of op `o` names.
    fn literal_str(c: &ZendCompile, o: &ZendOp) -> Vec<u8> {
        assert_eq!(o.op1_type, IS_CONST);
        c.literals[o.op1 as usize]
            .as_str()
            .expect("a string literal")
            .as_bytes()
            .to_vec()
    }

    #[test]
    fn a_partial_application_compiles_to_send_placeholder_and_its_conversion() {
        // `zend_compile_args_ex` and `zend_compile_call_partial` for a
        // callee not known at compile time.
        let c = compile("<?php $f = g(1, ?);").expect("compiles");
        let opcodes: Vec<u8> = c.ops.iter().map(|o| o.opcode).collect();
        assert_eq!(
            opcodes,
            vec![
                op::INIT_FCALL_BY_NAME,
                op::SEND_VAL_EX,
                op::SEND_PLACEHOLDER,
                op::CALLABLE_CONVERT_PARTIAL,
                op::ASSIGN,
                op::RETURN,
            ]
        );
        // The call's two positional arguments.
        assert_eq!(c.ops[0].extended_value, 2);
        // The placeholder: argument 2, sent to its slot.
        let p = &c.ops[2];
        assert_eq!((p.op1_type, p.op2_type, p.op2), (IS_UNUSED, IS_UNUSED, 2));
        assert_eq!(p.result, ex_num_to_var(1));
        // The conversion: a temporary, named after the file's code (no
        // file name here) and the line, no named placeholders, two cache
        // slots after the call's one.
        let conv = &c.ops[3];
        assert_eq!(conv.result_type, IS_TMP_VAR);
        assert_eq!(literal_str(&c, conv), b"{closure:pfa::1}".to_vec());
        assert_eq!((conv.op2_type, conv.op2), (IS_UNUSED, 0));
        assert_eq!(conv.extended_value, 8);
        assert_eq!(c.cache_size, 24);
    }

    /// The sites whose entries may stay over requests have their slots
    /// after all others, each its own, and no op keeps the mark.
    #[test]
    fn kept_slots_are_placed_after_the_others() {
        let src = "<?php function f(?A $a, int|string $n, A&B ...$v) {
            $a->m($a->p, A::$s); $a->p = N; $a->p .= 'x'; $a->p++; --$a->q; A::$s += 1;
            $a->r = &$n; $b = &$a->t; unset($a->p); global $g; $a->p[1] = isset($a->q->r);
            $a->{$n} = $a->$n(); foreach ($a->list as $a->v) { g($a->p, ...$n); }
            try { $b = $a instanceof A ? A::C : $a::C; } catch (A | B $e) { ++A::$s; }
            A::$s = [isset(A::$s), empty(A::$t), g(A::$s)]; $b = &A::$s; $a::$s ??= A::$s;
            return static fn() => $a?->p ?? empty($a->q);
        }";
        let mut c = compile(src).expect("compiles");
        let at = c.functions.iter().position(|(n, _)| n.as_bytes() == b"f");
        let (_, mut f) = c.functions.remove(at.expect("compiled"));
        let (others, kept) = (f.cache_size, f.kept_size);
        assert!(others > 0 && kept > 0);
        let marked = |c: &ZendCompile| {
            // (All ones is no slot: a closure's without one, a return's.)
            let m = |o: &&ZendOp| {
                (o.extended_value & KEPT_SLOT != 0 && o.extended_value != u32::MAX)
                    || (o.opcode == op::INIT_METHOD_CALL && o.result & KEPT_SLOT != 0)
            };
            c.ops.iter().filter(m).count()
        };
        assert!(marked(&f) > 0);
        assert_eq!(u32::from(f.place_kept_slots()) * 8, others);
        assert_eq!((f.cache_size, f.kept_size), (others + kept, 0));
        assert_eq!(marked(&f), 0);
        let mut words = 0;
        let mut seen = std::collections::HashSet::new();
        for o in &mut f.ops {
            let n = match o.opcode {
                op::INIT_METHOD_CALL | op::INIT_FCALL_BY_NAME | op::INIT_NS_FCALL_BY_NAME => 2,
                op::RECV | op::RECV_VARIADIC | op::INSTANCEOF | op::CATCH => 1,
                op::FETCH_CLASS_CONSTANT => 4,
                _ => 3,
            };
            let slot = kept_slot_of(o).map_or(0, |s| *s & !7);
            if slot >= others {
                assert!(seen.insert(slot) && slot + 8 * n <= f.cache_size);
                words += n;
            }
        }
        assert!(words > 0 && words * 8 <= kept);
        // Without such a site nothing is kept.
        let mut c = compile("<?php $a = N;").expect("compiles");
        assert_eq!(c.place_kept_slots(), crate::zend_execute::NO_KEPT);
    }

    #[test]
    fn named_placeholders_compile_as_c_compiles_them() {
        // A callee not known: each name sent as written, in
        // `named_positions` by its order; `...` a flag, no op; no
        // `ZEND_CHECK_UNDEF_ARGS`.
        let c = compile("<?php $f = g(?, c: ?, a: 1, b: ?, ...);").expect("compiles");
        let opcodes: Vec<u8> = c.ops.iter().map(|o| o.opcode).collect();
        assert_eq!(
            opcodes,
            vec![
                op::INIT_FCALL_BY_NAME,
                op::SEND_PLACEHOLDER,
                op::SEND_PLACEHOLDER,
                op::SEND_VAL_EX,
                op::SEND_PLACEHOLDER,
                op::CALLABLE_CONVERT_PARTIAL,
                op::ASSIGN,
                op::RETURN,
            ]
        );
        assert_eq!(c.ops[0].extended_value, 1);
        assert_eq!((c.ops[1].op2_type, c.ops[1].op2), (IS_UNUSED, 1));
        for at in [2, 3, 4] {
            assert_eq!(c.ops[at].op2_type, IS_CONST, "op {at} sent by name");
        }
        let conv = &c.ops[5];
        assert_eq!(
            conv.extended_value & ZEND_PARTIAL_FLAGS,
            ZEND_PARTIAL_USES_VARIADIC_PLACEHOLDER
        );
        assert_eq!(conv.op2_type, IS_CONST);
        let named = c.literals[conv.op2 as usize]
            .as_array()
            .expect("named_positions");
        assert_eq!(named.len(), 2);
        assert_eq!(named.get_str("c").and_then(Value::as_int), Some(0));
        assert_eq!(named.get_str("b").and_then(Value::as_int), Some(1));
    }

    #[test]
    fn a_known_callees_named_arguments_in_order_are_positional() {
        let c = compile(
            "<?php function g($a, $b, $c) {} $f = g(1, b: ?, c: ?); $h = g(1, c: ?, b: ?);",
        )
        .expect("compiles");
        let g = &c.functions[0].1;
        // `g(1, b: ?, c: ?)`: in order, all by position, no `named_positions`.
        assert_eq!(c.ops[0].opcode, op::INIT_FCALL);
        assert_eq!(c.ops[0].extended_value, 3);
        // `zend_vm_calc_used_stack(3, g)`.
        let frame = u32::try_from(CALL_FRAME_SLOT).expect("frame");
        let last_var = u32::try_from(g.vars.len()).expect("vars");
        let zval = u32::try_from(size_of::<Value>()).expect("zval");
        let used = (frame + 3 + g.t + last_var - g.num_args.min(3)) * zval;
        assert_eq!(c.ops[0].op1, used);
        assert_eq!(c.ops[1].opcode, op::SEND_VAL);
        for (at, num) in [(2, 2), (3, 3)] {
            let o = &c.ops[at];
            assert_eq!(
                (o.opcode, o.op2_type, o.op2),
                (op::SEND_PLACEHOLDER, IS_UNUSED, num)
            );
        }
        assert_eq!(c.ops[4].opcode, op::CALLABLE_CONVERT_PARTIAL);
        assert_eq!(c.ops[4].op2_type, IS_UNUSED);
        assert_eq!(c.ops[5].opcode, op::ASSIGN);
        // `g(1, c: ?, b: ?)`: `c` out of order, then `b` by name too.
        assert_eq!(c.ops[6].opcode, op::INIT_FCALL);
        assert_eq!(c.ops[6].extended_value, 1);
        assert_eq!(c.ops[7].opcode, op::SEND_VAL);
        for at in [8, 9] {
            let o = &c.ops[at];
            assert_eq!((o.opcode, o.op2_type), (op::SEND_PLACEHOLDER, IS_CONST));
        }
        let conv = &c.ops[10];
        assert_eq!(
            (conv.opcode, conv.op2_type),
            (op::CALLABLE_CONVERT_PARTIAL, IS_CONST)
        );
        let named = c.literals[conv.op2 as usize]
            .as_array()
            .expect("named_positions");
        assert_eq!(named.get_str("c").and_then(Value::as_int), Some(0));
        assert_eq!(named.get_str("b").and_then(Value::as_int), Some(1));
    }

    #[test]
    fn a_partial_application_is_named_after_its_function() {
        let c = compile("<?php function h() {\n    return g(?);\n}\ng(?);").expect("compiles");
        let h = &c.functions[0].1;
        let conv = h
            .ops
            .iter()
            .find(|o| o.opcode == op::CALLABLE_CONVERT_PARTIAL)
            .expect("the conversion");
        assert_eq!(literal_str(h, conv), b"{closure:pfa:h():2}".to_vec());
        // The script's own: an unused result freed.
        let at = c
            .ops
            .iter()
            .position(|o| o.opcode == op::CALLABLE_CONVERT_PARTIAL)
            .expect("the conversion");
        assert_eq!(literal_str(&c, &c.ops[at]), b"{closure:pfa::4}".to_vec());
        assert_eq!(c.ops[at + 1].opcode, op::FREE);
    }

    #[test]
    fn partial_applications_c_refuses_to_compile_are_unsupported() {
        // "Cannot create Closure for new expression", "Cannot combine
        // nullsafe operator with Closure creation": the old compiler's
        // errors. (Unpacking in one is the parser's.)
        assert!(compile("<?php $f = new A(?);").is_err());
        assert!(compile("<?php $f = $o?->m(?);").is_err());
        assert!(compile("<?php $f = $o?->p->m(?);").is_err());
    }
}
