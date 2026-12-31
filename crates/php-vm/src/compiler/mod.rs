// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Compilation types, declaration metadata, and standalone C-ops entry points.

pub(crate) mod attrs;
mod constexpr;
pub(crate) mod ct_eval;
pub(crate) mod decl;
#[cfg(test)]
mod decl_tree_tests;
pub(crate) mod meta;
pub(crate) use meta::{ActiveFn, DeclMeta};
pub mod optimizer;
pub(crate) mod stack;

pub use stack::CompileStackLimit;

use crate::ast::{self, Expr, ExprKind};
use crate::func::Fun;
use crate::opcode::DeclTable;
use php_runtime::{KeyRef, Kind, KindMut, Value, ZStr};
use std::collections::HashMap;
use std::rc::Rc;

/// Symbol kind bit: class/interface/trait/enum declaration.
pub(crate) const SYMBOL_CLASS: u8 = 1 << 0;
/// Symbol kind bit: function declaration.
pub(crate) const SYMBOL_FUNCTION: u8 = 1 << 1;
/// Symbol kind bit: global constant declaration.
pub(crate) const SYMBOL_CONST: u8 = 1 << 2;

/// The compiler's tables of names (variables, labels, `use` imports,
/// declared functions): keyed by identifiers of the script, so hashed with
/// [`rustc_hash::FxHasher`] rather than `SipHash`.
pub type FxMap<K, V> = HashMap<K, V, rustc_hash::FxBuildHasher>;

/// `zend_is_auto_global()` at compile time: whether `name` is a
/// superglobal (always global). Like php-src, naming one arms its JIT
/// creation: the VM creates `$_ENV`/`$_REQUEST` (and a JIT `$_SERVER`)
/// once the compilation finishes (see `crate::auto_globals`).
pub(crate) fn is_superglobal(name: &[u8]) -> bool {
    name.first() == Some(&b'_') && crate::auto_globals::note_compiled(name)
}

/// `zend_ast_is_short_circuited` (`Zend/zend_compile.c`): whether `e` ends a
/// chain containing `?->`.
pub(crate) fn contains_nullsafe(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Prop {
            object, nullsafe, ..
        }
        | ExprKind::MethodCall {
            object, nullsafe, ..
        } => *nullsafe || contains_nullsafe(object),
        ExprKind::Dim { base, .. } => contains_nullsafe(base),
        ExprKind::StaticProp { class, .. } | ExprKind::StaticCall { class, .. } => {
            matches!(&**class, ast::ClassRef::Expr(c) if contains_nullsafe(c))
        }
        _ => false,
    }
}

/// `dirname()` for `__DIR__`.
pub(crate) fn dirname(path: &[u8]) -> Vec<u8> {
    match path.iter().rposition(|&c| c == b'/') {
        Some(0) => b"/".to_vec(),
        Some(p) => path[..p].to_vec(),
        None => b".".to_vec(),
    }
}

/// `ns\\name` (`name` alone in the global namespace), allocated once at its
/// final size.
pub(crate) fn ns_join(ns: &[u8], name: &[u8]) -> Vec<u8> {
    if ns.is_empty() {
        return name.to_vec();
    }
    let mut v = Vec::with_capacity(ns.len() + 1 + name.len());
    v.extend_from_slice(ns);
    v.push(b'\\');
    v.extend_from_slice(name);
    v
}

/// `f` of the ASCII lower-case form of `name` (a key of the `use` import
/// maps), lowered on the stack when it is short.
pub(crate) fn with_lower<R>(name: &[u8], f: impl FnOnce(&[u8]) -> R) -> R {
    let mut buf = [0u8; 64];
    if let Some(dst) = buf.get_mut(..name.len()) {
        dst.copy_from_slice(name);
        dst.make_ascii_lowercase();
        return f(dst);
    }
    f(&name.to_ascii_lowercase())
}

/// A fatal error raised while compiling.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompileError {
    /// The message, as PHP prints it.
    pub message: String,
    /// The line.
    pub line: u32,
    /// `E_COMPILE_ERROR` (false) or `E_ERROR`-class… kept for display.
    pub is_parse: bool,
    /// Compile-time warnings accumulated before the fatal error.
    pub warnings: Vec<(i64, String, u32)>,
}

impl CompileError {
    pub(crate) fn new(
        message: impl Into<String>,
        line: u32,
        warnings: Vec<(i64, String, u32)>,
    ) -> Self {
        CompileError {
            message: message.into(),
            line,
            is_parse: false,
            warnings,
        }
    }
}

/// Result type of compiler functions.
pub type CResult<T> = Result<T, CompileError>;

/// A compiled file (or `eval` string). What an include of a file that has
/// run before reads comes first, in this order in memory.
#[derive(Debug)]
#[repr(C)]
pub struct CompiledUnit {
    /// What an include asks of the unit ([`CompiledUnit::brief`]).
    pub(crate) brief: std::cell::OnceCell<crate::include::UnitBrief>,
    /// The script cache holds the unit (opcache cached it, or read it back
    /// from its segment or file cache): its op arrays on C's ops are those
    /// compiled when it was cached (`Vm::compile_zend_ops_for_cache`), or
    /// it has none, never ones compiled later from a source read again.
    pub(crate) in_script_cache: std::cell::Cell<bool>,
    /// The anonymous class counter after this unit (see
    /// [`CompileOptions::anon_base`]).
    pub anon_end: u32,
    /// What compiling the unit did besides producing it, recorded so a
    /// cached unit can repeat it (`zend_persistent_script`'s
    /// `ping_auto_globals_mask` and friends). Filled by
    /// `Vm::compile_source_default`; empty for `eval` and fresh units.
    pub meta: UnitMeta,
    /// The top-level code.
    pub main: Fun,
    /// Functions to declare before execution (unconditional top-level).
    pub hoisted_functions: Vec<u32>,
    /// Classes to try to declare before execution (top-level).
    pub hoisted_classes: Vec<u32>,
    /// The unit's declaration table: the main op array's declarations
    /// (which `hoisted_functions` and `hoisted_classes` index), followed in
    /// compile order by every declaration nested deeper in the unit.
    pub decls: crate::func::Handle<DeclTable>,
    /// Compile-time warnings (level bits, message, line) to emit before
    /// execution.
    pub warnings: Vec<(i64, String, u32)>,
    /// What its declarations' constant expressions found in the class table
    /// ([`ct_eval::CtAsked`]), for a cache serving it again to check.
    pub(crate) ct_asked: Vec<ct_eval::CtAsked>,
    /// Held while the unit has functions in the script cache's segment.
    pub(crate) lease: Option<Rc<crate::bytecode_cache::for_all::Lease>>,
}

/// The side effects of compiling a file that a cache hit has to repeat.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UnitMeta {
    /// `CG(rtd_key_counter)` the unit was compiled from
    /// ([`CompileOptions::anon_base`]): anonymous class names embed it.
    /// The unit took the numbers up to [`CompiledUnit::anon_end`].
    pub anon_base: u32,
    /// `__COMPILER_HALT_OFFSET__` of the file, if it calls
    /// `__halt_compiler()`.
    pub halt_offset: Option<i64>,
    /// The auto-globals (`$_SERVER`, `$_ENV`, ... by registration index)
    /// the code names, whose just-in-time callbacks compiling armed.
    pub auto_globals: Vec<u8>,
    /// Compiled by opcache (`ZEND_COMPILE_DELAYED_BINDING`): the classes
    /// with a parent it did not bind as it compiled them are bound before
    /// the file runs where their parent is declared by then
    /// (`zend_accel_do_delayed_early_binding`).
    pub delayed_binding: bool,
}

/// The global constants `zend_try_ct_eval_const` (`Zend/zend_compile.c`)
/// may substitute while compiling: the persistent internal constants with
/// scalar values that are not deprecated (`can_ct_eval_const`), by their
/// case-sensitive name, shared by every compilation of a request; and,
/// for a compilation without `ZEND_COMPILE_NO_CONSTANT_SUBSTITUTION`, the
/// user constants defined before it ([`CtUserConstants`]).
#[derive(Clone, Default)]
pub struct CtConstants(
    Rc<crate::class::NameMap<Value>>,
    Option<Rc<std::cell::RefCell<Vec<CtLookup>>>>,
    Option<CtUserConstants>,
);

/// The value of a user constant (by its table key) the compiler may
/// substitute (`can_ct_eval_const`: not deprecated, a scalar or an array of
/// scalars), as [`crate::vm::Vm::ct_user_constant`] gives it.
#[derive(Clone)]
pub(crate) struct CtUserConstants(pub(crate) UserConstantLookup);

/// [`CtUserConstants`]' lookup, by the constant's table key.
pub(crate) type UserConstantLookup = Rc<dyn Fn(&[u8]) -> Option<Value>>;

/// A constant a compilation asked for, and what it was if it may be
/// substituted.
pub(crate) type CtLookup = (Box<[u8]>, Option<Value>);

impl CtConstants {
    /// Wraps a name → value table.
    pub(crate) fn new(constants: crate::class::NameMap<Value>) -> Self {
        Self(Rc::new(constants), None, None)
    }

    /// The same table, noting what is asked of it in the list returned.
    pub(crate) fn recording(&self) -> (Self, Rc<std::cell::RefCell<Vec<CtLookup>>>) {
        let log = Rc::default();
        (
            Self(self.0.clone(), Some(Rc::clone(&log)), self.2.clone()),
            log,
        )
    }

    /// The same table, with the user constants `user` gives.
    pub(crate) fn with_user(&self, user: CtUserConstants) -> Self {
        Self(self.0.clone(), self.1.clone(), Some(user))
    }

    /// The value of the constant `name`, if it may be substituted.
    pub fn get(&self, name: &[u8]) -> Option<Value> {
        let found = match self.0.get(name) {
            Some(v) => Some(v.clone()),
            None => self.2.as_ref().and_then(|user| (user.0)(name)),
        };
        if let Some(log) = &self.1 {
            let mut log = log.borrow_mut();
            if !log.iter().any(|(n, _)| **n == *name) {
                // (No holder of the constant's value: `ct_eval::detached`.)
                log.push((name.into(), found.as_ref().map(ct_eval::detached)));
            }
        }
        found
    }

    /// The number of substitutable constants.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether no constant may be substituted.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Whether these are all of the constants `all` that may be substituted
    /// but those `without` names, each with the value it has there: listed
    /// anew (`Vm::ct_constants`, once per request), the table would be this
    /// one again, fingerprint included.
    pub(crate) fn are_those_of<'a>(
        &self,
        all: impl Iterator<Item = (&'a ZStr, &'a Value)>,
        mut without: impl Iterator<Item = &'a ZStr> + Clone,
    ) -> bool {
        let mut found = 0;
        for (name, value) in all {
            match self.0.get(name) {
                Some(mine) if same_constant(mine, value) => found += 1,
                None if without.clone().any(|n| n == name) => {}
                _ => return false,
            }
        }
        found == self.0.len() && !without.any(|name| self.0.contains_key(name))
    }

    /// Whether the two are one table, not only equal ones.
    #[cfg(test)]
    pub(crate) fn shares_table(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    /// A hash of every substitutable constant's name and value: code
    /// compiled against one table may only be reused (from the bytecode
    /// cache) where the table is the same. Memoized per table.
    #[must_use]
    pub fn fingerprint(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        type Memo = Option<(std::rc::Weak<crate::class::NameMap<Value>>, u64)>;
        thread_local! {
            static MEMO: std::cell::RefCell<Memo> = const { std::cell::RefCell::new(None) };
        }
        let memo = MEMO.with(|m| {
            m.borrow()
                .as_ref()
                .filter(|(table, _)| std::ptr::eq(table.as_ptr(), Rc::as_ptr(&self.0)))
                .map(|(_, fp)| *fp)
        });
        if let Some(fp) = memo {
            return fp;
        }
        let mut entries: Vec<(&[u8], &Value)> =
            self.0.iter().map(|(k, v)| (k.as_bytes(), v)).collect();
        entries.sort_unstable_by(|a, b| a.0.cmp(b.0));
        let mut h = std::collections::hash_map::DefaultHasher::new();
        for (name, value) in entries {
            name.hash(&mut h);
            match value.kind() {
                Kind::Undef | Kind::Null => 0_u8.hash(&mut h),
                Kind::Bool(b) => (1_u8, *b).hash(&mut h),
                Kind::Int(i) => (2_u8, *i).hash(&mut h),
                Kind::Float(f) => (3_u8, f.to_bits()).hash(&mut h),
                Kind::Str(s) => (4_u8, s.as_bytes()).hash(&mut h),
                _ => 5_u8.hash(&mut h),
            }
        }
        let fp = h.finish();
        MEMO.with(|m| *m.borrow_mut() = Some((Rc::downgrade(&self.0), fp)));
        fp
    }
}

/// Whether two substitutable constants are one value: the scalar types
/// [`CtConstants::fingerprint`] tells apart, of the same type and bits.
fn same_constant(a: &Value, b: &Value) -> bool {
    match (a.kind(), b.kind()) {
        (Kind::Undef, Kind::Undef) | (Kind::Null, Kind::Null) => true,
        (Kind::Bool(a), Kind::Bool(b)) => *a == *b,
        (Kind::Int(a), Kind::Int(b)) => *a == *b,
        (Kind::Float(a), Kind::Float(b)) => a.to_bits() == b.to_bits(),
        (Kind::Str(a), Kind::Str(b)) => a.as_bytes() == b.as_bytes(),
        _ => false,
    }
}

impl std::fmt::Debug for CtConstants {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "CtConstants({} entries)", self.0.len())
    }
}

/// The builtins of `zend_try_compile_special_func_ex()` that compile to a
/// dedicated opcode or a constant here (bit order of
/// [`CompileOptions::special_builtins`]).
pub const SPECIAL_BUILTINS: &[&str] = &[
    "strlen",
    "count",
    "sizeof",
    "is_null",
    "is_bool",
    "is_int",
    "is_float",
    "is_string",
    "is_array",
    "is_object",
    "is_resource",
    "is_scalar",
    "boolval",
    "intval",
    "floatval",
    "strval",
    "gettype",
    "get_class",
    "get_called_class",
    "defined",
    "in_array",
    "array_key_exists",
    "chr",
    "ord",
    "array_slice",
    "call_user_func",
    "call_user_func_array",
];

/// The [`CompileOptions::special_builtins`] bit of lower-case `name`.
pub fn special_builtin_bit(name: &[u8]) -> Option<u32> {
    SPECIAL_BUILTINS
        .iter()
        .position(|n| n.as_bytes() == name)
        .and_then(|i| u32::try_from(i).ok())
        .map(|i| 1 << i)
}

/// Options for [`compile`].
#[derive(Clone, Debug, Default)]
pub struct CompileOptions {
    /// The file name used by `__FILE__` and diagnostics.
    pub filename: ZStr,
    /// Compiling `eval()`'d code.
    pub is_eval: bool,
    /// Class scope name for eval inside a class (for `__CLASS__`).
    pub eval_class: Option<ZStr>,
    /// `zend.assertions` value at compile time (`-1` drops asserts).
    pub assertions: i64,
    /// Parent class for `parent` in eval'd class-scope code.
    pub eval_parent: Option<ZStr>,
    /// Name given to the top-level closure (partial applications).
    pub closure_name: Option<ZStr>,
    /// Initial `strict_types`.
    pub strict_types: bool,
    /// Whether `sprintf` is currently registered as an internal function.
    pub sprintf_builtin: bool,
    /// Whether `array_map` is currently registered as an internal function.
    pub array_map_builtin: bool,
    /// Whether `strlen` is currently registered as an internal function.
    pub strlen_builtin: bool,
    /// The builtins `zend_try_compile_special_func()` may compile to
    /// dedicated opcodes.
    pub special_builtins: u32,
    /// `ZEND_COMPILE_NO_BUILTINS`: no call is compiled to a special
    /// function's opcode, whatever `special_builtins` says.
    pub no_builtins: bool,
    /// `EG(precision)` while compiling: the text of a float constant the
    /// compiler converts to a string (`convert_to_string` of a `.` operand,
    /// a folded operation's). `None` when it is not known (a constant
    /// expression compiled for evaluation later): such conversions are
    /// left to run time.
    pub precision: Option<i64>,
    /// The request-wide anonymous class counter at the start of this
    /// compilation (`CG(rtd_key_counter)`).
    pub anon_base: u32,
    /// Internal constants substituted at compile time.
    pub ct_constants: Option<CtConstants>,
    /// The values the bodies substituted for fetches of a class's own
    /// constants, by the class declaration's first source byte and the
    /// constant's name: the declaration's constant takes the body's value
    /// where they are the same, so that each literal holds the constant's
    /// own array, as C's `zend_try_ct_eval_class_const` shares it.
    pub body_class_consts: Vec<(u32, Vec<u8>, Value)>,
    /// The C stack model of compile-time `zend_check_stack_limit()`.
    pub stack_limit: Option<CompileStackLimit>,
    /// Zend opcodes with a `zend_set_user_opcode_handler()` hook.
    pub user_opcodes: Vec<&'static str>,
    /// `opcache.optimization_level` bits (`0` = disabled).
    pub optimization_level: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FnKind {
    Main,
    Function,
    Method,
    Closure,
    ConstExpr,
}

/// Class context while compiling methods.
#[derive(Clone, Debug)]
pub(crate) struct ClassCtx {
    pub name: ZStr,
    pub parent: Option<ZStr>,
    pub is_trait: bool,
    #[allow(dead_code)]
    pub is_interface: bool,
    pub is_anon: bool,
    /// The class's constants declared so far that a fetch of them is
    /// substituted by (`zend_try_ct_eval_class_const` of the active
    /// class): not deprecated, the expression folded to a scalar or a
    /// constant array ([`ct_eval::substitutable`]).
    pub ct_consts: Vec<(ZStr, Value)>,
}

/// The parameter send modes of a function known at compile time
/// (`zend_function->common`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FunctionInfo {
    /// `fbc->type == ZEND_INTERNAL_FUNCTION`.
    pub internal: bool,
    /// `fbc->common.required_num_args`.
    pub required: u32,
    /// The declared parameters, a variadic one included.
    pub num_params: u32,
    /// The last parameter is variadic (`ZEND_ACC_VARIADIC`).
    pub variadic: bool,
    /// Bit `i`: parameter `i` is sent by reference.
    pub by_ref: u64,
    /// The parameters' names (`zend_get_arg_num`); empty when unknown.
    pub param_names: std::rc::Rc<[ZStr]>,
}

impl FunctionInfo {
    /// The argument send modes of `func`.
    #[must_use]
    pub fn of(func: &crate::func::Func) -> Self {
        Self::from_flags(
            !func.is_user(),
            func.required(),
            func.params().iter().map(|p| (p.by_ref, p.variadic)),
        )
        .with_names(func.params().iter().map(|p| p.name.clone()))
    }

    /// The same, with the parameters' names.
    #[must_use]
    pub(crate) fn with_names(mut self, names: impl Iterator<Item = ZStr>) -> Self {
        self.param_names = names.collect();
        self
    }

    /// `zend_get_arg_num`: the 1-based position of the parameter called
    /// `name` (a variadic parameter is not matched by name).
    #[must_use]
    pub fn arg_num(&self, name: &[u8]) -> Option<usize> {
        let declared = self.num_params as usize - usize::from(self.variadic);
        self.param_names
            .iter()
            .take(declared)
            .position(|n| n.as_bytes() == name)
            .map(|i| i + 1)
    }

    /// From each declared parameter's (by reference, variadic) flags.
    pub(crate) fn from_flags(
        internal: bool,
        required: u32,
        params: impl Iterator<Item = (bool, bool)>,
    ) -> Self {
        let mut info = FunctionInfo {
            internal,
            required,
            ..Self::default()
        };
        for (i, (by_ref, variadic)) in params.enumerate() {
            if by_ref && i < 64 {
                info.by_ref |= 1u64 << i;
            }
            info.variadic = variadic;
            info.num_params = u32::try_from(i + 1).unwrap_or(u32::MAX);
        }
        info
    }

    /// `ARG_SHOULD_BE_SENT_BY_REF(fbc, i + 1)`: past the declared
    /// parameters, the variadic one's mode.
    #[must_use]
    pub fn sends_by_ref(&self, i: usize) -> bool {
        let declared = self.num_params as usize;
        let i = if i < declared {
            i
        } else if self.variadic {
            declared - 1
        } else {
            return false;
        };
        i < 64 && self.by_ref & (1u64 << i) != 0
    }
}

/// `CG(function_table)` when a compilation starts.
pub trait FunctionTable {
    /// The function `lcname`, if one is declared.
    fn find(&self, lcname: &[u8]) -> Option<FunctionInfo>;

    /// The preloaded user function `lcname` (`ZEND_ACC_PRELOADED`).
    fn preloaded(&self, _lcname: &[u8]) -> Option<Fun> {
        None
    }

    /// The parameter names of the function `lcname`.
    fn param_names(&self, _lcname: &[u8]) -> Option<Vec<ZStr>> {
        None
    }

    /// The internal class `lcname` of `CG(class_table)`, as the optimizer
    /// sees it (`zend_optimizer_get_class_entry`). Without a class table,
    /// `stdClass`, which every build has.
    fn internal_class(&self, lcname: &[u8]) -> Option<InternalClass> {
        (lcname == b"stdclass").then(InternalClass::std_class)
    }
}

/// What the optimizer reads of an internal class entry.
#[derive(Clone, Debug)]
pub struct InternalClass {
    /// `ce->name`.
    pub name: ZStr,
    /// A `new` of it makes a plain object nothing outside the function sees
    /// (`is_allocation_def`): no parent, `create_object`, constructor,
    /// destructor, `__get`, `__set` or `__isset`, and it can be
    /// instantiated.
    pub plain: bool,
    /// `ZEND_ACC_ALLOW_DYNAMIC_PROPERTIES`.
    pub allow_dynamic: bool,
}

impl InternalClass {
    /// `zend_standard_class_def`.
    #[must_use]
    pub fn std_class() -> Self {
        InternalClass {
            name: ZStr::from("stdClass"),
            plain: true,
            allow_dynamic: true,
        }
    }
}

/// A [`FunctionTable`] of two lookups: the declared functions, and the
/// preloaded user functions among them.
pub struct TableWithPreloaded<F, P>(pub F, pub P);

impl<F, P> std::fmt::Debug for TableWithPreloaded<F, P>
where
    F: Fn(&[u8]) -> Option<FunctionInfo>,
    P: Fn(&[u8]) -> Option<Fun>,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TableWithPreloaded")
    }
}

impl<F, P> FunctionTable for TableWithPreloaded<F, P>
where
    F: Fn(&[u8]) -> Option<FunctionInfo>,
    P: Fn(&[u8]) -> Option<Fun>,
{
    fn find(&self, lcname: &[u8]) -> Option<FunctionInfo> {
        (self.0)(lcname)
    }

    fn preloaded(&self, lcname: &[u8]) -> Option<Fun> {
        (self.1)(lcname)
    }
}

impl<F: Fn(&[u8]) -> Option<FunctionInfo>> FunctionTable for F {
    fn find(&self, lcname: &[u8]) -> Option<FunctionInfo> {
        self(lcname)
    }
}

/// Compiles a parsed program directly onto C's ops (`zend_compile` + `decl_builder`).
pub fn compile(
    program: &ast::Program,
    source: Rc<[u8]>,
    opts: CompileOptions,
) -> CResult<CompiledUnit> {
    let empty = |_: &[u8]| None;
    compile_with_functions(program, source, opts, &empty)
}

/// [`compile`] knowing the functions declared when it starts.
pub fn compile_with_functions(
    program: &ast::Program,
    source: Rc<[u8]>,
    opts: CompileOptions,
    functions: &dyn FunctionTable,
) -> CResult<CompiledUnit> {
    // SAFETY: `lookup` (and the `ZendCompile` environment holding it) is dropped
    // before `compile_with_functions` returns, so the erased lifetime never outlives
    // `functions`.
    let fn_ptr: *const (dyn FunctionTable + 'static) =
        unsafe { std::mem::transmute::<*const dyn FunctionTable, _>(functions) };
    let sp = opts.special_builtins;
    let has_sprintf = opts.sprintf_builtin;
    let has_array_map = opts.array_map_builtin;
    let has_strlen = opts.strlen_builtin;
    let lookup = crate::zend_compile::InternalLookup(Rc::new(move |lc: &[u8]| {
        // SAFETY: `functions` outlives this call.
        if let Some(info) = unsafe { (*fn_ptr).find(lc) } {
            let ref_modes: Vec<(bool, bool)> = (0..info.num_params as usize)
                .map(|i| (info.sends_by_ref(i), false))
                .collect();
            return Some(crate::zend_compile::Internal {
                refused: false,
                any_by_ref: info.by_ref != 0,
                deprecated: false,
                required: info.required,
                variadic: info.variadic,
                ref_modes,
                names: info.param_names.to_vec(),
            });
        }
        let present = special_builtin_bit(lc).is_some_and(|b| sp & b != 0)
            || (has_sprintf && lc == b"sprintf")
            || (has_array_map && lc == b"array_map")
            || (has_strlen && lc == b"strlen");
        present.then(|| crate::zend_compile::Internal {
            refused: false,
            any_by_ref: false,
            deprecated: false,
            required: 0,
            variadic: false,
            ref_modes: Vec::new(),
            names: Vec::new(),
        })
    }));
    let path = opts.filename.clone();
    let opt_level = opts.optimization_level;
    let anon_base = opts.anon_base;
    let assertions = opts.assertions;
    let ct_constants = opts.ct_constants.clone();
    crate::include::compile_standalone_core(
        program,
        &source,
        &path,
        &opts,
        false,
        opt_level,
        anon_base,
        assertions,
        Some(lookup),
        None,
        ct_constants,
        None,
        None,
        None,
        None,
        None,
    )
    .unwrap_or_else(|| {
        let line = crate::zend_compile::unsupported_line();
        Err(CompileError::new(
            format!(
                "Unsupported syntax in compiler ({}): {}",
                crate::zend_compile::unsupported_site(),
                crate::zend_compile::unsupported_what()
            ),
            line,
            Vec::new(),
        ))
    })
}

/// Whether a folded array holds an empty or one-byte string that is not
/// the shared interned instance, or a counted string key.
fn has_uninterned_strings(a: &php_runtime::ZArray) -> bool {
    // (A key in the word, which is not counted, is as good as interned: no
    // one sees a key's refcount, and copying the array for it would take a
    // folded constant's array from the literal, as C's does not.)
    a.keys()
        .any(|k| matches!(k.kind(), KeyRef::Str(s) if s.is_counted()))
        || a.values().any(|v| match v.kind() {
            Kind::Str(s) => s.len() <= 1 && !s.is_interned(),
            Kind::Array(inner) => has_uninterned_strings(inner),
            _ => false,
        })
}

/// The scanner makes empty and one-byte string literals the shared
/// interned `ZSTR_EMPTY_ALLOC()` / `ZSTR_CHAR(c)`.
pub(crate) fn intern_array_strings(a: &mut php_runtime::ZArray) {
    if !has_uninterned_strings(a) {
        return;
    }
    let table = a.make_mut();
    table.intern_str_keys();
    for (_, v) in table.iter_mut() {
        match v.kind_mut() {
            KindMut::Str(mut s) if s.len() <= 1 && !s.is_interned() => *s = s.interned(),
            KindMut::Array(mut inner) => intern_array_strings(&mut inner),
            _ => {}
        }
    }
}
