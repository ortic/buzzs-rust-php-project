// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Functions: user functions (compiled op arrays) and builtins.

use crate::class::Class;
use crate::few::Few;
pub use crate::fun::{Fun, Handle, WeakFun, WeakHandle};
use crate::opcode::Code;
use crate::opcode::ParamInfo;
use crate::types::TypeDecl;
use crate::vm::{Vm, VmResult};
use php_runtime::{Kind, Owned};
use php_runtime::{Obj, PhpRef, Value, ZStr};
use std::cell::{Cell, OnceCell, RefCell};
use std::fmt;
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicU64, Ordering};

/// Bumped on every change to the VM's function table (a declaration, an
/// include's hoisted declaration, a reset, a discard, a disable, a
/// re-registration). A JIT trace that inlines a user-function call
/// resolves the callee at plan time without a per-entry name lookup, so
/// its entry code compares this counter with the planned value and
/// disarms itself when they differ (see `jit.rs`).
#[cfg(not(feature = "zts"))]
pub(crate) static FUNC_TABLE_VERSION: AtomicU64 = AtomicU64::new(1);

#[cfg(feature = "zts")]
thread_local! {
    /// Per-thread function-table version under ZTS: one thread clearing its
    /// runtime caches does not disarm another thread's JIT traces. Heap-boxed
    /// so its address stays stable for the lifetime of the thread.
    static THREAD_FUNC_TABLE_VERSION: Box<AtomicU64> = Box::new(AtomicU64::new(1));
}

/// The function table's version ([`bump_func_table_version`]).
#[inline]
pub(crate) fn func_table_version() -> u64 {
    #[cfg(not(feature = "zts"))]
    {
        FUNC_TABLE_VERSION.load(Ordering::Relaxed)
    }
    #[cfg(feature = "zts")]
    {
        THREAD_FUNC_TABLE_VERSION.with(|v| v.load(Ordering::Relaxed))
    }
}

/// Records a change to the function table.
#[inline]
pub(crate) fn bump_func_table_version() {
    #[cfg(not(feature = "zts"))]
    {
        FUNC_TABLE_VERSION.fetch_add(1, Ordering::Relaxed);
    }
    #[cfg(feature = "zts")]
    {
        THREAD_FUNC_TABLE_VERSION.with(|v| {
            v.fetch_add(1, Ordering::Relaxed);
        });
    }
}

/// Function flags (`ZEND_ACC_*` subset).
pub mod flags {
    /// `public`
    pub const PUBLIC: u32 = 1 << 0;
    /// `protected`
    pub const PROTECTED: u32 = 1 << 1;
    /// `private`
    pub const PRIVATE: u32 = 1 << 2;
    /// Visibility mask.
    pub const VISIBILITY: u32 = PUBLIC | PROTECTED | PRIVATE;
    /// A builtin method whose handler only reads its object and arguments
    /// (calls no user code, looks at no frame, changes nothing before it
    /// can fail): the tape calls it without a frame of its own, and on an
    /// error makes the call again with its frame (`exec/tape/calls.rs`,
    /// `call_pure`). Kept out of the method's own flags.
    pub const PURE: u32 = 1 << 3;
    /// `static`
    pub const STATIC: u32 = 1 << 4;
    /// `final`
    pub const FINAL: u32 = 1 << 5;
    /// `abstract`
    pub const ABSTRACT: u32 = 1 << 6;
    /// `readonly` (properties/classes)
    pub const READONLY: u32 = 1 << 7;
    /// Closure.
    pub const CLOSURE: u32 = 1 << 8;
    /// Generator.
    pub const GENERATOR: u32 = 1 << 9;
    /// Variadic.
    pub const VARIADIC: u32 = 1 << 10;
    /// Returns by reference.
    pub const RETURN_REF: u32 = 1 << 11;
    /// `#[\Deprecated]`
    pub const DEPRECATED: u32 = 1 << 12;
    /// Arrow function.
    pub const ARROW: u32 = 1 << 13;
    /// Defined in an interface / abstract declaration without body.
    pub const NO_BODY: u32 = 1 << 14;
    /// Uses `func_get_args()` etc. (not tracked).
    pub const CTOR: u32 = 1 << 15;
    /// Trait method alias / copied from trait.
    pub const FROM_TRAIT: u32 = 1 << 16;
    /// Fake closure (`Closure::fromCallable`, first-class callable).
    pub const FAKE_CLOSURE: u32 = 1 << 17;
    /// `#[\NoDiscard]`
    pub const NODISCARD: u32 = 1 << 18;
    /// `public(set)`
    pub const SET_PUBLIC: u32 = 1 << 19;
    /// `protected(set)`
    pub const SET_PROTECTED: u32 = 1 << 20;
    /// `private(set)`
    pub const SET_PRIVATE: u32 = 1 << 21;
    /// Virtual (hooked, unbacked) property.
    pub const VIRTUAL: u32 = 1 << 22;
    /// A static native method that still receives `$this` when called on
    /// an instance (`XMLReader::open`'s `get_method` override).
    pub const STATIC_KEEPS_THIS: u32 = 1 << 23;
    /// A temporary native method made by a `get_method` handler
    /// (`internal_function.module` is NULL): it belongs to no extension.
    pub const NO_MODULE: u32 = 1 << 24;
    /// A native function whose argument-parsing errors (arity, type) have
    /// the argument values removed from every frame of the exception's
    /// backtrace (ext/sodium's `sodium_remove_param_values_from_backtrace`
    /// after a failed `zend_parse_parameters`).
    pub const SCRUB_ARG_ERROR_TRACE: u32 = 1 << 25;
    /// A property whose slot starts undefined but not `IS_PROP_UNINIT`
    /// (`__get()` & co. apply as after `unset()`): a virtual hooked
    /// redeclaration of a backed hooked parent property that had a default
    /// (`do_inherit_property`: "Default value was removed in child").
    pub const DEFAULT_UNSET: u32 = 1 << 26;
    /// Set-visibility mask.
    pub const SET_MASK: u32 = SET_PUBLIC | SET_PROTECTED | SET_PRIVATE;
    /// The lowest of the five bits (27..=31) of a builtin *function*'s
    /// flags that hold its frameless-call class (php-src's
    /// `ZEND_FRAMELESS_FUNCTION` infos), zero for none. Set at
    /// registration from the function's name (`crate::special`); methods,
    /// closures and trampolines never carry one.
    pub const FRAMELESS_SHIFT: u32 = 27;
    /// Mask of the frameless-call class bits (see [`FRAMELESS_SHIFT`]).
    pub const FRAMELESS: u32 = 0x1f << FRAMELESS_SHIFT;
}

/// A closure `use` binding.
#[derive(Clone, Debug)]
pub struct ClosureUse {
    /// Variable name.
    pub name: ZStr,
    /// By reference.
    pub by_ref: bool,
    /// The CV in the enclosing function (read when the closure is created).
    pub parent_cv: u32,
    /// The CV in the closure body.
    pub cv: u32,
    /// Implicit capture of an arrow function (no warning when undefined).
    pub implicit: bool,
}

/// A compiled user function, method or closure body.
///
/// (In this order: what `new`, making a closure and a closure's first call
/// ask a function for is on the first cache line of its allocation, after
/// the counts, 8 bytes.)
#[repr(C)]
pub struct UserFunction {
    /// The code.
    pub code: crate::func::Handle<Code>,
    /// Closure `use` variables.
    pub uses: Few<ClosureUse>,
    /// `ZEND_ACC_*` flags (visibility etc. for methods).
    pub flags: u32,
    /// What the plain-call test of `Vm::push_simple_ucall` needs to know
    /// about the declaration, worked out on the first call
    /// ([`UserFunction::call_shape`]), and what else is asked over and over.
    pub call_shape: CallShape,
    /// Number of required parameters.
    pub required: u32,
    /// First line.
    pub line_start: u32,
    // The rest is what compiling, errors and reflection read.
    /// Name as declared (namespaced for functions; `{closure}` for closures).
    pub name: ZStr,
    /// Parameters, one list with the op array's `arg_info`.
    pub params: crate::few::Few<ParamInfo>,
    /// Return type, one with the op array's.
    pub return_type: Option<crate::few::One<TypeDecl>>,
    /// Doc comment.
    pub doc_comment: Option<ZStr>,
    /// [`UserFunction::statics`] of a function in this process's memory.
    pub own_statics: Statics,
    /// Name of the class the function was declared in (methods, closures in
    /// methods), as written.
    pub class_name: Option<ZStr>,
    /// Attributes (name, args) for reflection.
    pub attributes: Few<crate::class::AttributeInfo>,
    /// For property hooks: the property name.
    pub hook_prop: Option<ZStr>,
    /// Last line.
    pub line_end: u32,
    /// The VM that holds the function's address last
    /// ([`crate::kept_cache::KeptCaches::hold_function`]); 0 for none.
    pub(crate) held_by: Cell<u32>,
}

/// The first cache line of a function's allocation, and its size (128 bytes
/// with the counts): a worker holds a declaration of every function of
/// every script it ran.
#[cfg(target_pointer_width = "64")]
const _: () =
    assert!(std::mem::offset_of!(UserFunction, name) <= 64 - 8 && size_of::<UserFunction>() <= 120);

/// A list of static variables, by slot.
pub type StaticList = RefCell<Vec<Option<PhpRef>>>;

/// The static variables of a function: most functions have none, so the
/// list is made when the first is asked for.
#[derive(Debug, Default)]
pub struct Statics(OnceCell<Box<Marked>>);

#[derive(Debug, Default)]
struct Marked {
    list: StaticList,
    /// The request (`Vm::request_id`) in which the function was given
    /// something to hold between calls (a static variable bound, a closure
    /// cached), 0 since that was dropped: the functions without the mark are
    /// not looked at, nor written, when a request ends or a unit is cleared.
    used: Cell<u64>,
}

impl Statics {
    /// Drops them.
    pub fn clear(&self) {
        if let Some(it) = self.0.get() {
            it.list.borrow_mut().clear();
        }
    }

    /// Takes them out.
    pub fn take(&self) -> Vec<Option<PhpRef>> {
        self.0.get().map_or_else(Vec::new, |it| it.list.take())
    }

    fn made(&self) -> &Marked {
        // (It stays with the function, past the request.)
        self.0
            .get_or_init(|| php_memlimit::persistent(Box::default))
    }
}

impl std::ops::Deref for Statics {
    type Target = StaticList;
    fn deref(&self) -> &StaticList {
        &self.made().list
    }
}

/// [`UserFunction::call_shape`]'s answer, cached in the function: whether
/// the declaration rules out the plain call path of `Vm::push_simple_ucall`
/// whatever the arguments, and whether the arguments' types must be checked
/// one by one. Starts unknown; every `UserFunction` literal sets
/// `CallShape::default()`.
///
/// With it, for a plain declaration, the instruction a plain call with `n`
/// Plain-call shape of a [`UserFunction`], filled once on first call and
/// read as one byte thereafter.
#[derive(Debug, Default)]
#[repr(C)]
pub struct CallShape {
    kind: Cell<u8>,
    /// [`UserFunction::has_statics`], worked out once: unknown,
    /// [`CallShape::NO_STATICS`] or [`CallShape::STATICS`].
    statics: Cell<u8>,
    /// [`UserFunction::use_cv`]: the compiled variable of the first of the
    /// `uses`, plus one; 0 when not worked out.
    first_use: Cell<u16>,
    /// Where [`UserFunction::zend_op_array`] is noted, once there is one:
    /// the code keeps it as long as it lives.
    number: crate::fun::Number,
}

impl CallShape {
    /// That of `f` for a copy all processes read, which nobody writes.
    pub(crate) fn for_all(f: &UserFunction, number: u32) -> Self {
        let (kind, statics) = (f.call_shape(), f.has_statics());
        let _ = f.use_cv(0);
        CallShape {
            kind: Cell::new(kind),
            statics: Cell::new(if statics {
                Self::STATICS
            } else {
                Self::NO_STATICS
            }),
            first_use: f.call_shape.first_use.clone(),
            number: crate::fun::Number::of_all(number),
        }
    }

    /// Not worked out yet.
    const UNKNOWN: u8 = 0;
    /// Deprecated, `#[\NoDiscard]`, body-less or a generator, with static
    /// variables, foreach or finally slots, a by-reference or variadic
    /// parameter, or more parameters than compiled variables.
    pub const NOT_PLAIN: u8 = 1;
    /// Plain, and no parameter has a type other than `mixed`.
    pub const UNTYPED: u8 = 2;
    /// Plain, with a parameter whose type each argument must pass.
    pub const TYPED: u8 = 3;
    /// The function declares no static variables.
    const NO_STATICS: u8 = 1;
    /// It declares some.
    const STATICS: u8 = 2;
}

impl fmt::Debug for UserFunction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "UserFunction({})", self.name)
    }
}

impl UserFunction {
    /// Its op array on C's ops, if it has one (a trait method's copy made
    /// from the trait's when first asked: `Code::zend_op_array_of`).
    #[inline]
    pub(crate) fn zend_op_array(&self) -> Option<&crate::zend_execute::OpArray> {
        // SAFETY: null, or the op array `first_op_array` found in this
        // function's code: a box in a cell that is set once, so it stays
        // where it is as long as the code, which the function holds.
        match unsafe { self.call_shape.number.own().as_ref() } {
            Some(oa) => Some(oa),
            None => self.first_op_array(),
        }
    }

    /// Its place in the thread's table.
    #[inline(always)]
    #[allow(clippy::inline_always)] // an address
    pub(crate) fn number(&self) -> &crate::fun::Number {
        &self.call_shape.number
    }

    /// Whether it lies in the script cache's segment, for all processes:
    /// nothing in it is ever written.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a load and a comparison
    pub(crate) fn is_for_all(&self) -> bool {
        self.number().is_for_all()
    }

    /// Static variables (`static $x`), shared by all calls.
    #[inline]
    pub fn statics(&self) -> &Statics {
        if self.is_for_all() {
            return crate::bytecode_cache::for_all::statics(self);
        }
        &self.own_statics
    }

    /// [`Self::statics`], if there can be any: a function all processes read
    /// may not have been asked for its own yet.
    #[inline]
    fn statics_made(&self) -> Option<&Statics> {
        if self.is_for_all() {
            return crate::bytecode_cache::for_all::statics_made(self);
        }
        Some(&self.own_statics)
    }

    /// Drops the static variables.
    pub(crate) fn clear_statics(&self) {
        if let Some(statics) = self.statics_made() {
            statics.clear();
        }
    }

    /// Marks the function as holding something between calls since request
    /// `request`; whether that request had not marked it yet.
    pub(crate) fn mark_used(&self, request: u64) -> bool {
        self.statics().made().used.replace(request) != request
    }

    /// Whether the function may hold something between calls.
    pub(crate) fn was_used(&self) -> bool {
        let made = self.statics_made().and_then(|s| s.0.get());
        made.is_some_and(|m| m.used.get() != 0)
    }

    /// The function holds nothing any more.
    pub(crate) fn clear_mark(&self) {
        if let Some(made) = self.statics_made().and_then(|s| s.0.get()) {
            made.used.set(0);
        }
    }

    /// [`Self::zend_op_array`] until there is one.
    #[inline(never)]
    fn first_op_array(&self) -> Option<&crate::zend_execute::OpArray> {
        if self.is_for_all() {
            return crate::bytecode_cache::for_all::op_array(self);
        }
        let oa = self.code.zend_op_array_of(std::ptr::from_ref(self))?;
        self.call_shape.number.note(oa);
        Some(oa)
    }

    /// The compiled variable bound variable `idx` of the closure is in:
    /// they follow the parameters, in their order (`zend_compile_closure_uses`).
    #[inline(always)]
    #[allow(clippy::inline_always)] // two loads of a line at hand
    pub(crate) fn use_cv(&self, idx: usize) -> Option<u32> {
        if idx >= self.uses.len() {
            return None;
        }
        #[allow(clippy::cast_possible_truncation)]
        // below `uses.len()`, which `find_first_use` saw fit
        match self.call_shape.first_use.get() {
            0 => self.find_first_use(idx),
            at => Some(u32::from(at) - 1 + idx as u32),
        }
    }

    /// [`Self::use_cv`] until it is known that they are in a row.
    #[cold]
    #[inline(never)]
    fn find_first_use(&self, idx: usize) -> Option<u32> {
        let first = self.uses.first()?.cv;
        let in_a_row = (first..).zip(self.uses.iter()).all(|(cv, u)| u.cv == cv);
        if let (true, Ok(at)) = (in_a_row, u16::try_from(first + 1)) {
            self.call_shape.first_use.set(at);
        }
        self.uses.get(idx).map(|u| u.cv)
    }

    /// The plain-call shape of the declaration ([`CallShape`]): computed
    /// from the flags, the op array's slot counts and the parameters on the
    /// first call and cached, as none of them changes once the function is
    /// shared. One load and compare per call where the checks it stands
    /// for were a dozen loads and a loop over the parameters.
    #[inline]
    pub fn call_shape(&self) -> u8 {
        let s = self.call_shape.kind.get();
        if s != CallShape::UNKNOWN {
            return s;
        }
        let s = self.compute_call_shape();
        self.call_shape.kind.set(s);
        s
    }

    /// Whether the function would be plain ([`Self::call_shape`]) but for
    /// its by-reference parameters: the shape a by-reference callback
    /// (`array_walk($a, function (&$v) {...})`) has, which a call that
    /// binds each such parameter to a reference it passes runs like a
    /// plain one.
    pub(crate) fn plain_but_by_ref(&self) -> bool {
        self.flags & (flags::DEPRECATED | flags::NODISCARD | flags::NO_BODY | flags::GENERATOR) == 0
            && self.code.num_statics == 0
            && self.params.len() <= self.code.cv_names.len()
            && u32::try_from(self.params.len()).is_ok()
            && !self.params.iter().any(|p| p.variadic)
            && self.params.iter().any(|p| p.by_ref)
    }

    #[cold]
    #[inline(never)]
    fn compute_call_shape(&self) -> u8 {
        if self.flags & (flags::DEPRECATED | flags::NODISCARD | flags::NO_BODY | flags::GENERATOR)
            != 0
            || self.code.num_statics != 0
            || self.params.len() > self.code.cv_names.len()
            // A variadic parameter too: the plain paths of the JIT and the
            // tape's whole-function calls bind every parameter from an
            // argument (a plain call passes at most one per parameter).
            || self.params.iter().any(|p| p.variadic || p.by_ref)
        {
            return CallShape::NOT_PLAIN;
        }
        if u32::try_from(self.params.len()).is_err() {
            return CallShape::NOT_PLAIN;
        }
        if self
            .params
            .iter()
            .any(|p| p.ty.as_ref().is_some_and(|t| !t.is_mixed()))
        {
            CallShape::TYPED
        } else {
            CallShape::UNTYPED
        }
    }

    /// Whether the function declares static variables (`static $x`). The
    /// count is two pointers away (its code's op array, cold lines both
    /// when a closure is only made, not called), so the answer, which never
    /// changes, is kept in the function's own line.
    #[inline]
    pub(crate) fn has_statics(&self) -> bool {
        let known = &self.call_shape.statics;
        if known.get() == CallShape::UNKNOWN {
            known.set(if self.code.num_statics == 0 {
                CallShape::NO_STATICS
            } else {
                CallShape::STATICS
            });
        }
        known.get() == CallShape::STATICS
    }

    /// Whether the function is a generator.
    pub fn is_generator(&self) -> bool {
        self.flags & flags::GENERATOR != 0
    }
    /// Whether the function is a closure.
    pub fn is_closure(&self) -> bool {
        self.flags & flags::CLOSURE != 0
    }
}

/// The handler of a builtin function.
pub type BuiltinFn = fn(&mut Vm, &mut Args) -> VmResult<Value>;

/// A pure method's result read from its object alone, for a call without
/// arguments (`ReflectionMethod::getName()`): what the handler returns, or
/// `None` where the handler is to run (its error, another kind of state).
/// The tape's call of a pure method takes it without building the call's
/// [`Args`] (`exec::tape::calls::pure_method_now`).
pub type GetterFn = fn(&php_runtime::Obj) -> Option<Value>;

/// Code a native function runs before its arguments are parsed, so also
/// when parsing them fails: ext/intl's `PHP_INTL_FUNCTION_WITH_ERROR_RESET`
/// resets the intl error before `ZEND_PARSE_PARAMETERS_START`. It runs
/// ahead of the errors and deprecations parsing raises (arity, types),
/// not those raised before the call is entered (an unknown named
/// parameter, `zend_handle_undef_args`'s "not passed"), and may run more
/// than once for one call.
pub type BeforeArgsFn = fn(&mut crate::vm::Vm);

/// The parsed part of a builtin's stub signature (`zend_internal_arg_info`).
#[derive(Clone, Debug, Default)]
pub struct Signature {
    /// Parameters (from the stub signature).
    pub params: Vec<ParamInfo>,
    /// Default values of optional parameters (`None` when not a simple
    /// literal; the handler then supplies it).
    pub defaults: Vec<Value>,
    /// Number of required parameters.
    pub required: u32,
    /// Return type.
    pub return_type: Option<TypeDecl>,
}

impl<N> From<crate::builtins::sig::Sig<N>> for Signature {
    fn from(s: crate::builtins::sig::Sig<N>) -> Self {
        Signature {
            params: s.params,
            defaults: s.defaults,
            required: s.required,
            return_type: s.ret,
        }
    }
}

/// The stub text a builtin's [`Signature`] is parsed from on first use.
#[derive(Clone)]
enum StubText {
    /// Built already (no text to parse).
    None,
    /// A signature from the binary's read-only data.
    Static(&'static str),
    /// A signature built at run time.
    Owned(Box<str>),
}

/// A builtin (internal) function or method.
///
/// Its [`Signature`] (parameters, defaults, required count, return type) is
/// parsed from the stub text on first use: php-src has these tables
/// compiled in, and parsing all ~10,000 stubs at start-up cost about 14 M
/// instructions a process, while a script uses a handful. The signature's
/// C-style `zend_internal_function.handler` entry point (`ZEND_DO_ICALL`):
/// reads `ZEND_CALL_ARG(call, 1..=n)` straight from `ExecuteData` (`slots`)
/// without constructing `Args` or cloning `Rc<Builtin>`. Returns `Some(res)`
/// after releasing `slots[0..n]`, or `None` to fall back to `zend_do_icall_slow`.
///
/// C's `zif_*(execute_data, return_value)`: the arguments (`slots`, `n`)
/// and the slot the result goes to (`ret`); the answer one byte, in a
/// register ([`IcallRet`]).
pub(crate) type ZendIcallFn = unsafe fn(
    &mut crate::vm::Vm,
    &crate::zend_execute::InternalFunction,
    *mut Value,
    usize,
    *mut Value,
) -> IcallRet;

/// What a [`ZendIcallFn`] did.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub(crate) enum IcallRet {
    /// Declined: arguments and `ret` untouched; the generic protocol runs.
    Declined,
    /// The result written to `ret`, the arguments released.
    Done,
    /// Thrown (`EG(exception)`): the throw in `Vm::icall_thrown`, the
    /// arguments released, `ret` not written.
    Threw,
}

/// Compact inline copy of a [`Builtin`]'s direct-call metadata, populated once
/// on first [`Vm::zend_icall_direct_ex`] / [`zend_icall_resolve`] so every
/// generic `ZEND_DO_ICALL` validates arity and up to 4 parameter masks without
/// touching `OnceCell`s (`sig`, `accepts`, `plain_call_known`).
#[derive(Clone, Copy)]
pub(crate) struct DirectMeta {
    /// 0 = uninitialized, 1 = plain Named fast path ok, 2 = ineligible.
    pub(crate) state: u8,
    pub(crate) required: u8,
    /// `u8::MAX` when variadic or `> 254` params.
    pub(crate) max_args: u8,
    /// Non-variadic parameter count (`sig.params.len() - variadic`).
    pub(crate) upto: u8,
    /// First by-ref parameter index (`u8::MAX` if none).
    pub(crate) first_ref: u8,
    /// The counts of arguments a usual call may have
    /// ([`Vm::zend_icall_direct_ex`]): what the function takes, short of
    /// its first by-reference parameter, at most 16, and at most 4 when it
    /// has more than 4 parameters. No count at all while the record is not
    /// made, for an ineligible function and for one with more than 16
    /// parameters.
    pub(crate) quick_min: u8,
    /// See [`Self::quick_min`].
    pub(crate) quick_max: u8,
    /// The last parameter's mask: a variadic one's, for the arguments past
    /// the table.
    pub(crate) accepts_last: u32,
    /// Inline parameter type masks for params `0..4`; past the last
    /// parameter `accepts_last`. (No mask has a reference's bit: a reference
    /// is never taken by its mask alone.)
    pub(crate) accepts_inline: [u32; 4],
}

impl DirectMeta {
    pub(crate) const UNINIT: Self = Self {
        state: 0,
        required: 0,
        max_args: 0,
        upto: 0,
        first_ref: u8::MAX,
        quick_min: u8::MAX,
        quick_max: 0,
        accepts_last: u32::MAX,
        accepts_inline: [u32::MAX; 4],
    };
}

/// One builtin function or method (`zend_internal_function`).
///
/// The parsed [`Signature`] is built on first use from the stub text
/// (`from_static_stub`), so start-up only records the function's name,
/// flags, handler and stub slice (~5,000 signatures are never parsed in a
/// run that does not call them). Callers continue to read the signature's
/// fields read through `Deref` (`b.params`, `b.required`, ...) as when
/// they were plain fields.
#[derive(Clone)]
pub struct Builtin {
    /// Name as declared.
    pub name: ZStr,
    /// Flags (visibility/static for methods, `VARIADIC`, `RETURN_REF`).
    pub flags: u32,
    /// The handler.
    pub handler: BuiltinFn,
    /// Packed inline metadata for `zend_icall_direct_ex` / `zend_icall_zero_arg`.
    pub(crate) direct_meta: Cell<DirectMeta>,
    /// The parsed signature, once parsed.
    sig: OnceCell<Signature>,
    /// The stub text `sig` is parsed from.
    text: StubText,
    /// [`Builtin::plain_call`], once worked out: [`PLAIN_UNKNOWN`],
    /// [`PLAIN_NO`], [`PLAIN_NAMED`], [`PLAIN_UNNAMED`] or
    /// [`PLAIN_NAMED_REF`].
    plain: Cell<u8>,
    /// [`Builtin::fast_eval_id`] plus one, once worked out
    /// ([`FAST_UNKNOWN`] before).
    fast: Cell<u8>,
    /// [`Builtin::leaf_id`] plus one, once worked out (0 before).
    leaf: Cell<u16>,
    /// The position of the first by-reference parameter
    /// ([`Builtin::plain_call_upto`]), [`NO_REF_PARAM`] when there is none;
    /// worked out with `plain`.
    first_ref: Cell<u8>,
    /// [`Builtin::accepts`], once worked out.
    accepts: OnceCell<Box<[u32]>>,
    /// [`Builtin::name_str`], once asked for.
    name_str: OnceCell<Box<str>>,
    /// The resolved defaults of parameters whose stub default is a name
    /// (`SORT_STRING`, `Class::CONST`, `UNKNOWN`), by position
    /// ([`Builtin::cached_default`]): filled on first use.
    named_defaults: RefCell<Vec<NamedDefault>>,
    /// Bitmask of parameter positions `0..8` known to have `NamedDefault::Absent`
    /// (e.g. `UNKNOWN` or no default): skips `RefCell` borrow in `builtin_default`.
    pub(crate) named_default_absent: Cell<u8>,
    /// [`Builtin::getter`], when the method has one.
    getter: Cell<Option<GetterFn>>,
    /// The method's [`crate::ext::QuickMethodFn`], once asked for
    /// ([`Method::quick`]).
    quick: OnceCell<Option<crate::ext::QuickMethodFn>>,
    /// The method's [`crate::ext::QuickCallFn`] likewise
    /// ([`Method::quick_call`]).
    quick_call: OnceCell<Option<crate::ext::QuickCallFn>>,
    /// [`Builtin::before_args`], when the function has one.
    before_args: Cell<Option<BeforeArgsFn>>,
}

/// One parameter's entry of [`Builtin::cached_default`].
#[derive(Clone, Debug, Default)]
pub(crate) enum NamedDefault {
    /// Not looked up yet, or not kept (resolved again on every call).
    #[default]
    Unresolved,
    /// No default the call supplies (`UNKNOWN`, or a default that is no
    /// constant name).
    Absent,
    /// A scalar constant's value.
    Value(Value),
}

/// The array functions the tape does in place on a variable's array
/// (`calls::arr_mut_plain`, `calls::by_ref0_plain`), by name
/// ([`Builtin::in_place_kind`]).
pub(crate) mod in_place {}

/// [`Builtin::plain_call`] not worked out yet.
const PLAIN_UNKNOWN: u8 = 0;
/// [`Builtin::fast_eval_id`] not worked out yet.
const FAST_UNKNOWN: u8 = 0;
/// Not a plain call.
const PLAIN_NO: u8 = 1;
/// A plain call whose frame carries the function's name.
const PLAIN_NAMED: u8 = 2;
/// A plain call whose frame has no name: `call_user_func()` and
/// `call_user_func_array()` called by name, which php-src compiles to the
/// callback's own call (`zend_compile_func_cuf`), so no frame of theirs
/// shows in a backtrace.
const PLAIN_UNNAMED: u8 = 3;
/// [`PLAIN_NAMED`] for a function with a by-reference parameter: a plain
/// call only while the call's arguments stop before it
/// ([`Builtin::plain_call_upto`]); [`Builtin::plain_call`] answers
/// [`PlainCall::No`] for it.
const PLAIN_NAMED_REF: u8 = 4;
/// [`Builtin::first_ref`] of a function without by-reference parameters.
const NO_REF_PARAM: u8 = u8::MAX;

/// The bit of [`Builtin::accepts`] a value has: its `types::mask` type
/// bit (`null`, `false`, `true`, `int`, `float`, `string`, `array`,
/// `object`, `resource` are bits 0 to 8 there), [`ACCEPT_REF`] for a
/// reference. A parameter's entry has the bit when zpp takes the value as
/// it is, the test `call::accepts_without_coercion` makes.
#[inline]
pub(crate) fn accept_bit(v: &Value) -> u32 {
    // (By type code: a table is read where a `match` jumped.)
    ACCEPT_BITS[usize::from(v.ty() & 31)]
}

/// [`accept_bit`] by type code.
static ACCEPT_BITS: [u32; 32] = {
    use crate::types::mask;
    use php_runtime::value::ty;
    let mut t = [0; 32];
    t[ty::UNDEF as usize] = mask::NULL;
    t[ty::NULL as usize] = mask::NULL;
    t[ty::FALSE as usize] = mask::FALSE;
    t[ty::TRUE as usize] = mask::TRUE;
    t[ty::LONG as usize] = mask::LONG;
    t[ty::DOUBLE as usize] = mask::DOUBLE;
    t[ty::STRING as usize] = mask::STRING;
    t[ty::ARRAY as usize] = mask::ARRAY;
    t[ty::OBJECT as usize] = mask::OBJECT;
    t[ty::RESOURCE as usize] = mask::RESOURCE;
    t[ty::REFERENCE as usize] = ACCEPT_REF;
    t
};

/// Whether `v` passes a [`Builtin::accepts`] entry `bits`: its
/// [`accept_bit`], or a Closure at a `callable` parameter (it needs no
/// coercion).
#[inline]
pub(crate) fn accepted(v: &Value, bits: u32) -> bool {
    if accept_bit(v) & bits != 0 {
        return true;
    }
    bits & crate::types::mask::CALLABLE != 0
        && matches!(v.kind(), Kind::Object(o) if crate::typecheck::is_closure_class(crate::object::class_of(o)))
}

/// [`accept_bit`] of a reference: only a parameter that takes anything
/// (untyped, `mixed`, by reference, unchecked) has it.
const ACCEPT_REF: u32 = 1 << 31;

/// A [`Builtin::accepts`] entry's mark of a parameter typed with class
/// names (`DateTimeZone $object`): an object is checked against the
/// declared type by [`accepted_param`] instead of being left to the
/// generic call. No value has it as its [`accept_bit`].
pub(crate) const ACCEPT_CLASS: u32 = 1 << 30;

/// [`accepted`], and for a parameter with [`ACCEPT_CLASS`], an object of
/// one of its classes (`zend_parse_arg_obj`'s `instanceof_function`, which
/// takes it as it is). `i` is the argument's position in a call of `b`.
#[inline(always)]
#[allow(clippy::inline_always)] // once per argument of an internal call
pub(crate) fn accepted_param(v: &Value, bits: u32, b: &Builtin, i: usize) -> bool {
    accepted(v, bits) || accepted_param_class(v, bits, b, i)
}

/// [`accepted_param`] of an object for a class-typed parameter.
#[cold]
#[inline(never)]
fn accepted_param_class(v: &Value, bits: u32, b: &Builtin, i: usize) -> bool {
    if bits & ACCEPT_CLASS == 0 || !v.ty_in(php_runtime::tymask::OBJECT) {
        return false;
    }
    let params = &b.signature().params;
    params
        .get(i)
        .or_else(|| params.last().filter(|_| b.flags & flags::VARIADIC != 0))
        .and_then(|p| p.ty.as_ref())
        .is_some_and(|ty| crate::call::param_accepts(ty, v))
}

/// The [`Builtin::accepts`] entry of parameter `p`: every bit when its
/// type is not checked against the argument before the handler runs (no
/// type, `mixed`, a by-reference parameter, whose type the handler checks
/// as `Z_PARAM_ARRAY_EX(.., 0, 1)` of `array_pop()` does, or one marked
/// unchecked), else the value tags its type takes without coercion
/// (`iterable` takes an array; an object only for `object`, a class type
/// is checked by the generic call).
fn param_accepts(p: &ParamInfo) -> u32 {
    use crate::types::mask;
    match &p.ty {
        Some(ty)
            if !p.by_ref && p.promote & crate::opcode::UNCHECKED_TYPE == 0 && !ty.is_mixed() =>
        {
            let scalar = mask::NULL
                | mask::BOOL
                | mask::LONG
                | mask::DOUBLE
                | mask::STRING
                | mask::ARRAY
                | mask::OBJECT
                | mask::RESOURCE;
            let iterable = if ty.mask & mask::ITERABLE != 0 {
                mask::ARRAY
            } else {
                0
            };
            let class = if !ty.classes.is_empty() && ty.intersections.is_empty() {
                ACCEPT_CLASS
            } else {
                0
            };
            (ty.mask & (scalar | mask::CALLABLE)) | iterable | class
        }
        _ => u32::MAX,
    }
}

/// How a call by name of a builtin can run on the tape ([`Builtin::plain_call`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PlainCall {
    /// Through the generic call.
    No,
    /// Directly; the frame carries the function's name.
    Named,
    /// Directly; the frame has no name.
    Unnamed,
}

impl Builtin {
    /// A builtin with an already built signature.
    pub fn new(name: ZStr, sig: Signature, flags: u32, handler: BuiltinFn) -> Self {
        Builtin {
            name,
            flags,
            handler,
            direct_meta: Cell::new(DirectMeta::UNINIT),
            sig: OnceCell::from(sig),
            text: StubText::None,
            plain: Cell::new(PLAIN_UNKNOWN),
            fast: Cell::new(FAST_UNKNOWN),
            leaf: Cell::new(0),
            first_ref: Cell::new(NO_REF_PARAM),
            accepts: OnceCell::new(),
            name_str: OnceCell::new(),
            named_defaults: RefCell::new(Vec::new()),
            named_default_absent: Cell::new(0),
            getter: Cell::new(None),
            quick: OnceCell::new(),
            quick_call: OnceCell::new(),
            before_args: Cell::new(None),
        }
    }

    /// Gives the function the [`BeforeArgsFn`] `f`.
    pub(crate) fn set_before_args(&self, f: BeforeArgsFn) {
        self.before_args.set(Some(f));
    }

    /// The function's [`BeforeArgsFn`], if it has one.
    #[must_use]
    pub fn before_args(&self) -> Option<BeforeArgsFn> {
        self.before_args.get()
    }

    /// Gives the method the [`GetterFn`] `g`, which must answer as its
    /// handler does for a call without arguments.
    pub(crate) fn getter(&self) -> Option<GetterFn> {
        self.getter.get()
    }

    /// Sets [`Builtin::getter`].
    pub(crate) fn set_getter(&self, g: GetterFn) {
        self.getter.set(Some(g));
    }

    /// Packed direct-call metadata (`DirectMeta`), computed once on first use.
    #[inline]
    pub(crate) fn direct_meta(&self) -> DirectMeta {
        let m = self.direct_meta.get();
        if php_runtime::hint::expected(m.state != 0) {
            return m;
        }
        self.compute_direct_meta()
    }

    /// [`Self::direct_meta`] read in place.
    #[inline]
    pub(crate) fn direct_meta_ref(&self) -> &DirectMeta {
        if php_runtime::hint::unexpected(self.direct_meta.get().state == 0) {
            self.compute_direct_meta();
        }
        // SAFETY: the record is written once, by `compute_direct_meta`,
        // which has run; nothing writes it afterwards.
        unsafe { &*self.direct_meta.as_ptr() }
    }

    /// The record as it stands, made or not: before it is, no count of
    /// arguments is within its `quick_min..=quick_max`. Not to be held
    /// across [`Self::direct_meta`].
    #[inline(always)]
    #[allow(clippy::inline_always)] // a pointer
    pub(crate) fn direct_meta_now(&self) -> &DirectMeta {
        // SAFETY: the record is written once, by `compute_direct_meta`; a
        // caller that sees it not made does not keep the borrow.
        unsafe { &*self.direct_meta.as_ptr() }
    }

    #[cold]
    #[inline(never)]
    fn compute_direct_meta(&self) -> DirectMeta {
        let (kind, first_ref) = self.plain_call_known();
        if kind != PlainCall::Named {
            let m = DirectMeta {
                state: 2,
                ..DirectMeta::UNINIT
            };
            self.direct_meta.set(m);
            return m;
        }
        let sig = self.signature();
        let nparams = sig.params.len();
        let variadic = self.flags & flags::VARIADIC != 0;
        let max_args = if variadic || nparams >= usize::from(u8::MAX) {
            u8::MAX
        } else {
            #[allow(clippy::cast_possible_truncation)]
            {
                nparams as u8
            }
        };
        let upto = if variadic {
            nparams.saturating_sub(1)
        } else {
            nparams
        };
        let table = self.accepts();
        let accepts_last = table.last().copied().unwrap_or(u32::MAX) & !ACCEPT_REF;
        let mut accepts_inline = [accepts_last; 4];
        for (slot, &mask) in accepts_inline.iter_mut().zip(table) {
            *slot = mask & !ACCEPT_REF;
        }
        let (quick_min, quick_max) = if upto > 16 || sig.required > 16 {
            (DirectMeta::UNINIT.quick_min, DirectMeta::UNINIT.quick_max)
        } else {
            let masks = if table.len() <= 4 { 16 } else { 4 };
            #[allow(clippy::cast_possible_truncation)]
            {
                let max = first_ref.min(usize::from(max_args)).min(masks);
                (sig.required as u8, max as u8)
            }
        };
        #[allow(clippy::cast_possible_truncation)]
        let m = DirectMeta {
            state: 1,
            quick_min,
            quick_max,
            required: sig.required.min(u32::from(u8::MAX)) as u8,
            max_args,
            upto: upto.min(usize::from(u8::MAX)) as u8,
            first_ref: first_ref.min(usize::from(u8::MAX)) as u8,
            accepts_last,
            accepts_inline,
        };
        self.direct_meta.set(m);
        m
    }

    /// A builtin whose signature is parsed from the static stub `text` on
    /// first use (`name` and `flags` come from the caller's scan of it).
    pub(crate) fn from_static_stub(
        name: ZStr,
        text: &'static str,
        flags: u32,
        handler: BuiltinFn,
    ) -> Self {
        Builtin {
            name,
            flags,
            handler,
            direct_meta: Cell::new(DirectMeta::UNINIT),
            sig: OnceCell::new(),
            text: StubText::Static(text),
            plain: Cell::new(PLAIN_UNKNOWN),
            fast: Cell::new(FAST_UNKNOWN),
            leaf: Cell::new(0),
            first_ref: Cell::new(NO_REF_PARAM),
            accepts: OnceCell::new(),
            name_str: OnceCell::new(),
            named_defaults: RefCell::new(Vec::new()),
            named_default_absent: Cell::new(0),
            getter: Cell::new(None),
            quick: OnceCell::new(),
            quick_call: OnceCell::new(),
            before_args: Cell::new(None),
        }
    }

    /// [`Self::from_static_stub`] for a stub built at run time.
    pub(crate) fn from_stub(name: ZStr, text: &str, flags: u32, handler: BuiltinFn) -> Self {
        Builtin {
            name,
            flags,
            handler,
            direct_meta: Cell::new(DirectMeta::UNINIT),
            sig: OnceCell::new(),
            text: StubText::Owned(text.into()),
            plain: Cell::new(PLAIN_UNKNOWN),
            fast: Cell::new(FAST_UNKNOWN),
            leaf: Cell::new(0),
            first_ref: Cell::new(NO_REF_PARAM),
            accepts: OnceCell::new(),
            name_str: OnceCell::new(),
            named_defaults: RefCell::new(Vec::new()),
            named_default_absent: Cell::new(0),
            getter: Cell::new(None),
            quick: OnceCell::new(),
            quick_call: OnceCell::new(),
            before_args: Cell::new(None),
        }
    }

    /// This builtin under another name (`alias`), sharing the stub.
    pub(crate) fn renamed(&self, name: ZStr) -> Self {
        Builtin {
            name,
            // Depend on the name.
            direct_meta: Cell::new(DirectMeta::UNINIT),
            plain: Cell::new(PLAIN_UNKNOWN),
            fast: Cell::new(FAST_UNKNOWN),
            leaf: Cell::new(0),
            ..self.clone()
        }
    }

    /// The kept resolution of parameter `i`'s named default
    /// (`Vm::builtin_default`): [`NamedDefault::Absent`] when the call
    /// supplies no default, a constant's scalar value, or
    /// [`NamedDefault::Unresolved`] when not resolved yet or not kept.
    #[inline]
    pub(crate) fn cached_default(&self, i: usize) -> NamedDefault {
        self.named_defaults
            .borrow()
            .get(i)
            .cloned()
            .unwrap_or_default()
    }

    /// Keeps the resolution of parameter `i`'s named default for
    /// [`Builtin::cached_default`]: `None` for no default, or a scalar
    /// (`null`, a bool, an int or a float, which owns no memory) that
    /// depends on nothing a request can change. The table lives with the
    /// function, beyond the request, so its allocation is not counted as
    /// the request's memory (`memory_get_usage()`).
    pub(crate) fn cache_default(&self, i: usize, v: Option<&Value>) {
        let entry = match v.map(|v| (v, v.kind())) {
            None => {
                if i < 8 {
                    self.named_default_absent
                        .set(self.named_default_absent.get() | (1u8 << i));
                }
                NamedDefault::Absent
            }
            Some((v, Kind::Undef | Kind::Null | Kind::Bool(_) | Kind::Int(_) | Kind::Float(_))) => {
                NamedDefault::Value(v.clone())
            }
            Some(_) => return,
        };
        let Ok(mut table) = self.named_defaults.try_borrow_mut() else {
            return;
        };
        php_memlimit::persistent(|| {
            if table.len() <= i {
                table.resize(i + 1, NamedDefault::Unresolved);
            }
        });
        if let Some(slot) = table.get_mut(i) {
            *slot = entry;
        }
    }

    /// The signature, parsed from the stub on the first call.
    #[inline]
    pub fn signature(&self) -> &Signature {
        self.sig.get_or_init(|| self.parse_stub())
    }

    /// The id under which a one-argument call of this function may be
    /// evaluated without its handler (`crate::call::fe`; `fe::NONE`
    /// otherwise). Worked out once, from the name.
    #[inline]
    pub(crate) fn fast_eval_id(&self) -> u8 {
        match self.fast.get() {
            FAST_UNKNOWN => {
                // (A deprecated function, an alias such as `doubleval`, is
                // called whole: its deprecation is raised each call.)
                let id = if self.flags & flags::DEPRECATED == 0 {
                    crate::call::fast_eval_id(self.name.as_bytes())
                } else {
                    crate::call::fe::NONE
                };
                self.fast.set(id + 1);
                id
            }
            f => f - 1,
        }
    }

    /// The id of the function's leaf class (`crate::special::leaf`;
    /// `leaf::NONE` otherwise): a function whose handler, for arguments
    /// of the class's shapes, reports nothing, throws nothing and runs
    /// no PHP code, so the tape calls it without a frame. Worked out
    /// once, from the name.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a load and a test, many callers per call
    pub(crate) fn leaf_id(&self) -> u16 {
        match self.leaf.get() {
            0 => self.leaf_id_slow(),
            f => f - 1,
        }
    }

    #[cold]
    #[inline(never)]
    fn leaf_id_slow(&self) -> u16 {
        let id = crate::special::leaf_id(self.name.as_bytes());
        self.leaf.set(id.wrapping_add(1));
        id
    }

    /// The worked-out [`Builtin::plain`] code. Not recursive (the slow path
    /// stores it, then it is read again), so that the two answers above
    /// inline into their callers: as a recursive function each was an
    /// out-of-line call of ~36 instructions in the tape's native call.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a load and a test
    fn plain_code(&self) -> u8 {
        let code = self.plain.get();
        if code != PLAIN_UNKNOWN {
            return code;
        }
        self.plain_call_slow();
        self.plain.get()
    }

    /// [`Builtin::plain_call`] decided per call rather than per function:
    /// the answer for a call whose arguments stop before the returned
    /// position, the first by-reference parameter's (`usize::MAX` when
    /// there is none). php-src's `ZEND_SEND_VAL`/`ZEND_SEND_VAR` of the
    /// arguments before it are the same whatever comes after them, so
    /// `preg_match($re, $s)` or `str_replace($a, $b, $c)` is as plain as
    /// `strlen($s)`; an argument at or past the position is sent by
    /// reference (`ZEND_SEND_REF`, `calls::send_ref`) or the call is not
    /// plain. Worked out once.
    #[inline]
    pub(crate) fn plain_call_upto(&self) -> (PlainCall, usize) {
        match self.plain_code() {
            PLAIN_NAMED => (PlainCall::Named, usize::MAX),
            PLAIN_UNNAMED => (PlainCall::Unnamed, usize::MAX),
            PLAIN_NAMED_REF => (PlainCall::Named, usize::from(self.first_ref.get())),
            _ => (PlainCall::No, usize::MAX),
        }
    }

    /// [`Builtin::plain_call_upto`] inline, for a caller that has just
    /// called it (`calls::prepare`): the answer is worked out then, and
    /// a second out-of-line call is not needed to read it again. Always
    /// inline: merely `#[inline]`, it stayed a call of its own (11
    /// instructions of every prepared builtin call).
    #[inline(always)]
    #[allow(clippy::inline_always)] // a load and a match, once per call
    pub(crate) fn plain_call_known(&self) -> (PlainCall, usize) {
        match self.plain.get() {
            PLAIN_NAMED => (PlainCall::Named, usize::MAX),
            PLAIN_UNNAMED => (PlainCall::Unnamed, usize::MAX),
            PLAIN_NAMED_REF => (PlainCall::Named, usize::from(self.first_ref.get())),
            PLAIN_UNKNOWN => self.plain_call_upto(),
            _ => (PlainCall::No, usize::MAX),
        }
    }

    /// The name as `&str` (a builtin's name is ASCII; one that is not
    /// UTF-8 gives `""`), validated once: [`Args::func_name_str`] ran
    /// `str::from_utf8` on every call (74 instructions of a
    /// `current($arr)`, which passes its name along for its errors).
    #[inline]
    pub fn name_str(&self) -> &str {
        self.name_str.get_or_init(|| {
            // Persistent, like the parsed signature: the copy is not the
            // memory of the request that calls the function first.
            php_memlimit::persistent(|| {
                std::str::from_utf8(self.name.as_bytes())
                    .unwrap_or("")
                    .into()
            })
        })
    }

    /// Whether a plain call with `n` arguments sent one by reference
    /// ([`Builtin::plain_call_upto`]'s position is below `n`), from the
    /// two cells directly once the answer is worked out: the call into
    /// `plain_call_upto` cost a tape builtin call ~33 instructions.
    #[inline(always)]
    #[allow(clippy::inline_always)] // two loads and a compare, per builtin call
    pub(crate) fn sends_ref_within(&self, n: usize) -> bool {
        match self.plain.get() {
            PLAIN_NAMED_REF => usize::from(self.first_ref.get()) < n,
            PLAIN_UNKNOWN => self.plain_call_upto().1 < n,
            _ => false,
        }
    }

    /// Whether the parameter at `pos` is by reference (a position past the
    /// declared ones: the variadic one's), and whether it is
    /// `ZEND_ARG_SEND_PREFER_REF` (by reference when the argument is a
    /// variable, by value otherwise).
    #[inline]
    pub(crate) fn param_ref_at(&self, pos: usize) -> (bool, bool) {
        let ps = &self.signature().params;
        match ps.get(pos).or_else(|| ps.last().filter(|l| l.variadic)) {
            Some(p) if p.by_ref => (true, p.promote & crate::opcode::PREFER_REF != 0),
            _ => (false, false),
        }
    }

    /// Per parameter, the [`accept_bit`]s of the values zpp takes as they
    /// are (`call_builtin_impl`'s positional fast path; anything else is
    /// coerced or rejected there): argument `i` of a direct call is taken
    /// when `accept_bit(arg) & accepts[min(i, len - 1)] != 0`, a position
    /// past the declared ones being the variadic parameter's. Empty when
    /// every parameter takes anything, so a call of such a function tests
    /// nothing. Worked out once.
    #[inline]
    pub(crate) fn accepts(&self) -> &[u32] {
        self.accepts.get_or_init(|| self.accepts_slow())
    }

    #[cold]
    #[inline(never)]
    fn accepts_slow(&self) -> Box<[u32]> {
        let sig = self.signature();
        // A table of the function, like its parsed signature: persistent,
        // not the memory of the request that happens to call the function
        // first (`memory_get_usage()` around a builtin's first call:
        // ext/standard/tests/serialize/bug81142.phpt).
        php_memlimit::persistent(|| {
            let table: Vec<u32> = sig.params.iter().map(param_accepts).collect();
            if table.iter().all(|&m| m == u32::MAX) {
                Box::default()
            } else {
                table.into_boxed_slice()
            }
        })
    }

    #[cold]
    #[inline(never)]
    fn plain_call_slow(&self) {
        let first_ref = self.signature().params.iter().position(|p| p.by_ref);
        let code = if self.flags & (flags::DEPRECATED | flags::NODISCARD) != 0 {
            PLAIN_NO
        } else if let Some(pos) = first_ref {
            // A position past `u8::MAX - 1` (none is) is never reached.
            self.first_ref
                .set(u8::try_from(pos).unwrap_or(NO_REF_PARAM - 1));
            PLAIN_NAMED_REF
        } else if matches!(
            self.name.as_bytes(),
            b"call_user_func" | b"call_user_func_array"
        ) {
            PLAIN_UNNAMED
        } else {
            PLAIN_NAMED
        };
        self.plain.set(code);
    }

    /// Parses the stub text. The tables are persistent in php-src
    /// (`zend_internal_arg_info`), so parsing them mid-request does not show
    /// in `memory_get_usage()`.
    #[cold]
    #[inline(never)]
    fn parse_stub(&self) -> Signature {
        let text: &str = match &self.text {
            StubText::None => return Signature::default(),
            StubText::Static(t) => t,
            StubText::Owned(t) => t,
        };
        php_memlimit::cached(|| {
            let s = crate::builtins::sig::parse_sig_borrowed(text);
            debug_assert_eq!(
                s.variadic,
                crate::builtins::sig::sig_head(text).variadic,
                "variadic scan of {text}"
            );
            Signature::from(s)
        })
    }
}

impl std::ops::Deref for Builtin {
    type Target = Signature;

    #[inline]
    fn deref(&self) -> &Signature {
        self.signature()
    }
}

impl std::ops::DerefMut for Builtin {
    /// Parses the stub first if needed (`zend_test` edits the arginfo of
    /// some of its functions after registration).
    fn deref_mut(&mut self) -> &mut Signature {
        self.signature();
        // Worked out again from the edited signature.
        self.plain.set(PLAIN_UNKNOWN);
        self.accepts = OnceCell::new();
        self.named_defaults = RefCell::new(Vec::new());
        self.sig.get_mut().expect("signature initialised above")
    }
}

impl fmt::Debug for Builtin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Builtin({})", self.name)
    }
}

/// A callable function body.
#[derive(Clone, Debug)]
pub enum Func {
    /// User code.
    User(Fun),
    /// Rust code.
    Builtin(Rc<Builtin>),
}

impl Func {
    /// The declared name.
    pub fn name(&self) -> &ZStr {
        match self {
            Func::User(u) => &u.name,
            Func::Builtin(b) => &b.name,
        }
    }

    /// The parameters.
    #[inline]
    pub fn params(&self) -> &[ParamInfo] {
        match self {
            Func::User(u) => &u.params,
            Func::Builtin(b) => &b.params,
        }
    }

    /// Flags.
    #[inline]
    pub fn flags(&self) -> u32 {
        match self {
            Func::User(u) => u.flags,
            Func::Builtin(b) => b.flags,
        }
    }

    /// Number of required parameters.
    pub fn required(&self) -> u32 {
        match self {
            Func::User(u) => u.required,
            Func::Builtin(b) => b.required,
        }
    }

    /// Number of required parameters as Reflection shows them: with a
    /// native's `@self-counted` parameters, which the VM does not count.
    pub fn reflected_required(&self) -> u32 {
        match self {
            Func::User(u) => u.required,
            Func::Builtin(b) => b
                .params
                .iter()
                .rposition(|p| p.promote & crate::opcode::SELF_COUNTED != 0)
                .and_then(|i| u32::try_from(i + 1).ok())
                .map_or(b.required, |n| n.max(b.required)),
        }
    }

    /// Return type.
    pub fn return_type(&self) -> Option<&TypeDecl> {
        match self {
            Func::User(u) => u.return_type.as_deref(),
            Func::Builtin(b) => b.return_type.as_ref(),
        }
    }

    /// Whether argument `n` (0-based) is passed by reference.
    ///
    /// Inline: `ZEND_SEND_*` asks it once per argument of every call, and
    /// out of line it was a call of ~30 instructions per argument (the
    /// builtin arm's lazy parameter list stays an out-of-line call on its
    /// first use only).
    #[inline]
    pub fn arg_by_ref(&self, n: usize) -> bool {
        let p = self.params();
        if let Some(pi) = p.get(n) {
            return pi.by_ref;
        }
        p.last().is_some_and(|l| l.variadic && l.by_ref)
    }

    /// Whether the function is variadic.
    pub fn is_variadic(&self) -> bool {
        self.params().last().is_some_and(|p| p.variadic)
    }

    /// Whether this is user code.
    pub fn is_user(&self) -> bool {
        matches!(self, Func::User(_))
    }

    /// Whether this is a static method.
    pub fn is_static(&self) -> bool {
        self.flags() & flags::STATIC != 0
    }

    /// Whether this function is a closure.
    pub fn is_closure(&self) -> bool {
        self.flags() & flags::CLOSURE != 0
    }

    /// Identity comparison.
    pub fn ptr_eq(a: &Func, b: &Func) -> bool {
        match (a, b) {
            (Func::User(x), Func::User(y)) => crate::func::Fun::ptr_eq(x, y),
            (Func::Builtin(x), Func::Builtin(y)) => Rc::ptr_eq(x, y),
            _ => false,
        }
    }
}

/// A method of a class.
#[derive(Debug)]
pub struct Method {
    /// Name as declared (case preserved).
    pub name: ZStr,
    /// The body.
    pub func: Func,
    /// `ZEND_ACC_*` flags.
    pub flags: u32,
    /// The class that declares the method (`scope`).
    pub scope: Weak<Class>,
    /// The class at the root of the prototype chain (for protected access
    /// checks).
    pub proto_scope: Weak<Class>,
}

impl Method {
    /// The declaring class.
    ///
    /// # Panics
    /// Panics if the class was dropped (classes live for the whole request).
    pub fn scope(&self) -> Rc<Class> {
        self.scope.upgrade().expect("method scope class alive")
    }

    /// The [`crate::ext::QuickMethodFn`] of a native instance method (of
    /// its exceptions, its module), asked for once: what a call without
    /// arguments answers when it only reads the object's state.
    #[inline]
    pub(crate) fn quick(&self) -> Option<crate::ext::QuickMethodFn> {
        let Func::Builtin(b) = &self.func else {
            return None;
        };
        *b.quick.get_or_init(|| {
            if self.is_static() || b.flags & (flags::DEPRECATED | flags::NODISCARD) != 0 {
                return None;
            }
            crate::zend_execute::quick_method(self.scope().name.as_bytes(), b.name.as_bytes())
        })
    }

    /// The [`crate::ext::QuickCallFn`] of a native instance method likewise.
    #[inline]
    pub(crate) fn quick_call(&self) -> Option<crate::ext::QuickCallFn> {
        let Func::Builtin(b) = &self.func else {
            return None;
        };
        *b.quick_call.get_or_init(|| {
            if self.is_static() || b.flags & (flags::DEPRECATED | flags::NODISCARD) != 0 {
                return None;
            }
            crate::zend_execute::quick_call_fn(self.scope().name.as_bytes(), b.name.as_bytes())
        })
    }

    /// Whether `class` is the method's scope (`fbc->common.scope == ce`),
    /// without taking a handle on the scope as [`Method::scope`] does.
    #[inline]
    #[must_use]
    pub fn is_scope(&self, class: &Rc<Class>) -> bool {
        std::ptr::eq(self.scope.as_ptr(), Rc::as_ptr(class))
    }

    /// Visibility flags.
    pub fn visibility(&self) -> u32 {
        self.flags & flags::VISIBILITY
    }

    /// Whether the method is static.
    pub fn is_static(&self) -> bool {
        self.flags & flags::STATIC != 0
    }

    /// Whether the method is abstract.
    pub fn is_abstract(&self) -> bool {
        self.flags & flags::ABSTRACT != 0
    }
}

/// Shared slice for [`ArgPassed`] when all positional arguments (`<= 16`)
/// were passed without named-argument holes.

/// Positional argument values for a builtin handler (`ZEND_CALL_ARG`).
///
/// When a builtin runs directly on `ExecuteData` with no synthesized trailing
/// defaults, this borrows `ExecuteData`'s argument slots directly (zero clones,
/// zero refcount bumps, zero `Vec` pushes). Falls back to an owned `Vec<Value>`
/// for calls with defaults, coercions, named arguments, or in-place mutation.
#[derive(Debug, Default)]
pub struct ArgValues {
    borrowed_ptr: *const Value,
    borrowed_len: usize,
    owned: Vec<Value>,
}

impl ArgValues {
    /// Creates an owned buffer with capacity `cap`.
    #[must_use]
    pub fn with_capacity(cap: usize) -> Self {
        ArgValues {
            borrowed_ptr: std::ptr::null(),
            borrowed_len: 0,
            owned: Vec::with_capacity(cap),
        }
    }

    /// Whether this view currently borrows `ExecuteData`'s argument slots
    /// without an extra owned copy (`ZEND_CALL_ARG`).
    #[must_use]
    #[inline(always)]
    #[allow(clippy::inline_always)]
    pub fn is_borrowed(&self) -> bool {
        !self.borrowed_ptr.is_null()
    }

    /// Appends a value (owned mode).
    #[inline(always)]
    #[allow(clippy::inline_always)]
    pub(crate) fn push(&mut self, v: Value) {
        debug_assert!(self.borrowed_ptr.is_null());
        self.owned.push(v);
    }

    /// Appends values from an iterator (owned mode).
    #[inline]
    pub(crate) fn extend<I: IntoIterator<Item = Value>>(&mut self, iter: I) {
        debug_assert!(self.borrowed_ptr.is_null());
        self.owned.extend(iter);
    }

    /// Consumes into an owned `Vec<Value>`, cloning only if currently borrowed.
    #[inline]
    pub(crate) fn into_vec(self) -> Vec<Value> {
        if !self.borrowed_ptr.is_null() {
            // SAFETY: borrowed slice is valid while this `Args` lives.
            let slice = unsafe { std::slice::from_raw_parts(self.borrowed_ptr, self.borrowed_len) };
            slice.to_vec()
        } else {
            self.owned
        }
    }

    /// Mutable access to slot `i`, materializing a borrowed view into `owned`
    /// on the rare handlers that mutate an argument slot in place.
    #[inline]
    pub fn get_mut(&mut self, i: usize) -> Option<&mut Value> {
        if !self.borrowed_ptr.is_null() {
            // SAFETY: borrowed slice is valid while this `Args` lives.
            let slice = unsafe { std::slice::from_raw_parts(self.borrowed_ptr, self.borrowed_len) };
            self.owned.clear();
            self.owned.extend(slice.iter().cloned());
            self.borrowed_ptr = std::ptr::null();
            self.borrowed_len = 0;
        }
        self.owned.get_mut(i)
    }

    /// Releases all values (pointer clear when borrowed; fast copy drop when
    /// owned).
    #[inline(always)]
    #[allow(clippy::inline_always)]
    pub(crate) fn release_in_place(&mut self) {
        if !self.borrowed_ptr.is_null() {
            self.borrowed_ptr = std::ptr::null();
            self.borrowed_len = 0;
        } else if !self.owned.is_empty() {
            release_arg_copies(&mut self.owned);
        }
    }

    /// Moves the owned `Vec<Value>` out for pooling (`Args::release_into`).
    #[inline(always)]
    #[allow(clippy::inline_always)]
    pub(crate) fn take_owned(&mut self) -> Vec<Value> {
        self.borrowed_ptr = std::ptr::null();
        self.borrowed_len = 0;
        std::mem::take(&mut self.owned)
    }
}

impl From<Vec<Value>> for ArgValues {
    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn from(owned: Vec<Value>) -> Self {
        ArgValues {
            borrowed_ptr: std::ptr::null(),
            borrowed_len: 0,
            owned,
        }
    }
}

impl ArgValues {
    /// Capacity of the owned backing vector (0 for borrowed `ExecuteData` args).
    #[inline(always)]
    #[allow(clippy::inline_always)]
    pub(crate) fn owned_capacity(&self) -> usize {
        self.owned.capacity()
    }
}

impl std::ops::Deref for ArgValues {
    type Target = [Value];
    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn deref(&self) -> &[Value] {
        if !self.borrowed_ptr.is_null() {
            // SAFETY: valid for the duration of the builtin call.
            unsafe { std::slice::from_raw_parts(self.borrowed_ptr, self.borrowed_len) }
        } else {
            &self.owned
        }
    }
}

impl<'a> IntoIterator for &'a ArgValues {
    type Item = &'a Value;
    type IntoIter = std::slice::Iter<'a, Value>;
    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

/// Static lookup table of passed-argument bit slices: `PASSED_TABLE[n][..total]`
/// has `n` `true`s followed by `total - n` `false`s (for `n <= total <= 16`).
const PASSED_TABLE: [[bool; 16]; 17] = {
    let mut t = [[false; 16]; 17];
    let mut n = 0;
    while n <= 16 {
        let mut i = 0;
        while i < n {
            t[n][i] = true;
            i += 1;
        }
        n += 1;
    }
    t
};

/// Passed-argument flags for a builtin handler.
///
/// For positional calls with `total <= 16` (including optional trailing
/// defaults) and no named-argument holes, stores only `(prefix_true, total_len)`
/// and derefs to `&PASSED_TABLE[prefix_true][..total_len]` with zero heap writes.
#[derive(Debug, Default)]
pub struct ArgPassed {
    prefix_true: usize,
    total_len: usize,
    bits: Vec<bool>,
}

impl ArgPassed {
    /// Creates a buffer with capacity `cap`.
    #[must_use]
    pub fn with_capacity(cap: usize) -> Self {
        ArgPassed {
            prefix_true: 0,
            total_len: 0,
            bits: Vec::with_capacity(cap),
        }
    }

    /// Marks `0..n` as passed (zero heap writes when `n <= 16`).
    #[inline(always)]
    #[allow(clippy::inline_always)]
    pub(crate) fn set_prefix_true(&mut self, n: usize) {
        debug_assert!(self.bits.is_empty());
        if n <= 16 {
            self.prefix_true = n;
            self.total_len = n;
        } else {
            self.prefix_true = 0;
            self.total_len = 0;
            self.bits.resize(n, true);
        }
    }

    /// Appends one passed flag.
    #[inline(always)]
    #[allow(clippy::inline_always)]
    pub(crate) fn push(&mut self, b: bool) {
        if self.total_len != 0 {
            self.bits.resize(self.prefix_true, true);
            self.bits.resize(self.total_len, false);
            self.prefix_true = 0;
            self.total_len = 0;
        }
        self.bits.push(b);
    }

    /// Clears all flags without freeing capacity.
    #[inline(always)]
    #[allow(clippy::inline_always)]
    pub(crate) fn clear(&mut self) {
        self.prefix_true = 0;
        self.total_len = 0;
        if !self.bits.is_empty() {
            self.bits.clear();
        }
    }

    /// Moves the owned `Vec<bool>` out for pooling.
    #[inline(always)]
    #[allow(clippy::inline_always)]
    pub(crate) fn take_owned(&mut self) -> Vec<bool> {
        self.prefix_true = 0;
        self.total_len = 0;
        std::mem::take(&mut self.bits)
    }

    /// Capacity of the backing `Vec<bool>` (for unit tests).
    #[cfg(test)]
    pub(crate) fn owned_capacity(&self) -> usize {
        self.bits.capacity()
    }
}

impl From<Vec<bool>> for ArgPassed {
    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn from(bits: Vec<bool>) -> Self {
        ArgPassed {
            prefix_true: 0,
            total_len: 0,
            bits,
        }
    }
}

impl std::ops::Deref for ArgPassed {
    type Target = [bool];
    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn deref(&self) -> &[bool] {
        if self.bits.is_empty() {
            &PASSED_TABLE[self.prefix_true][..self.total_len]
        } else {
            &self.bits
        }
    }
}

/// Arguments of a builtin call.
#[derive(Debug, Default)]
pub struct Args {
    /// Positional arguments (by-ref parameters receive `Value::Reference`).
    /// Missing optional arguments skipped by named arguments are filled with
    /// the stub default or `Value::Null` (see [`Args::passed`]).
    pub values: ArgValues,
    /// Which positions were actually passed.
    pub passed: ArgPassed,
    /// Extra named arguments collected by a variadic parameter.
    pub named: Vec<(ZStr, Value)>,
    /// `$this` for methods.
    pub this: Option<Obj>,
    /// The called scope (`static::`).
    pub called: Option<Rc<Class>>,
    /// The function being called.
    pub func: Option<Rc<Builtin>>,
}

impl Args {
    /// Empties the argument record in place for reuse in [`crate::vm::CallBufs`],
    /// shrinking buffers back to the prewarmed 8-slot size only if a request
    /// grew them far beyond steady state, or they lie among its blocks.
    pub(crate) fn reset_for_pool(&mut self) {
        self.values.borrowed_ptr = std::ptr::null();
        self.values.borrowed_len = 0;
        self.values.owned.clear();
        if self.values.owned.capacity() > 32 || php_memlimit::is_of_requests(&self.values.owned) {
            self.values.owned = Vec::with_capacity(8);
        }
        self.passed.clear();
        if self.passed.bits.capacity() > 32 || php_memlimit::is_of_requests(&self.passed.bits) {
            self.passed.bits = Vec::with_capacity(8);
        }
        self.named.clear();
        if self.named.capacity() > 8 || php_memlimit::is_of_requests(&self.named) {
            self.named = Vec::new();
        }
        self.this = None;
        self.called = None;
        self.func = None;
    }

    /// Constructs a zero-allocation, zero-drop stack `Args` borrowing
    /// `slots[0..total]` directly from `ExecuteData` (`ZEND_CALL_ARG`) and
    /// holding a non-owning bitwise copy of `func` (matching C's raw
    /// `EX(func)` pointer: eliminates `Rc::clone` and `drop_glue::<Args>`).
    ///
    /// Caller MUST call [`Args::finish_borrowed`] after the handler returns
    /// and MUST NOT drop the returned `ManuallyDrop<Args>`.
    ///
    /// # Safety
    /// `slots..slots.add(total)` and `func` must remain alive for the entire
    /// duration of the handler call, and `passed <= total <= 16`.
    #[inline(always)]
    #[allow(clippy::inline_always)]
    pub(crate) unsafe fn borrowed_on_stack(
        slots: *const Value,
        passed: usize,
        total: usize,
        func: &Rc<Builtin>,
    ) -> std::mem::ManuallyDrop<Self> {
        debug_assert!(passed <= total && total <= 16);
        // SAFETY: `func` stays alive for the call; `ManuallyDrop` ensures this
        // non-owning bitwise copy never decrements `func`'s refcount.
        let func_borrow = unsafe { std::ptr::read(func) };
        std::mem::ManuallyDrop::new(Args {
            values: ArgValues {
                borrowed_ptr: slots,
                borrowed_len: total,
                owned: Vec::new(),
            },
            passed: ArgPassed {
                prefix_true: passed,
                total_len: total,
                bits: Vec::new(),
            },
            named: Vec::new(),
            this: None,
            called: None,
            func: Some(func_borrow),
        })
    }

    /// Cold cleanup if a handler unexpectedly replaced `values` or `named` on
    /// a borrowed stack `Args` (e.g., `zend_test`), without touching the
    /// non-owning `func` handle.
    #[cold]
    #[inline(never)]
    unsafe fn release_borrowed_cold(args: &mut std::mem::ManuallyDrop<Self>) {
        let _ = std::mem::take(&mut args.values);
        let _ = std::mem::take(&mut args.named);
    }

    /// Completes a [`Self::borrowed_on_stack`] call with zero `drop_glue::<Args>`
    /// and zero `Rc::drop` on the common path.
    ///
    /// # Safety
    /// `args` must have been created by [`Self::borrowed_on_stack`].
    #[inline(always)]
    #[allow(clippy::inline_always)]
    pub(crate) unsafe fn finish_borrowed(args: &mut std::mem::ManuallyDrop<Self>) {
        if php_runtime::hint::unexpected(
            args.values.owned_capacity() != 0 || args.named.capacity() != 0,
        ) {
            // SAFETY: caller contract.
            unsafe { Self::release_borrowed_cold(args) };
        }
    }
}

/// The handler's copy of a sent argument (a builtin call's [`Args`],
/// php-src's handler reading it in the frame): a handle's count
/// incremented inline, where `Value::clone` is an out-of-line call
/// dispatching on the tag (~23 instructions an argument).
#[inline(always)]
#[allow(clippy::inline_always)] // once per argument of a builtin call
pub(crate) fn copy_arg(v: &Value) -> Value {
    match v.kind() {
        Kind::Str(s) => Value::Str(s.clone()),
        Kind::Array(a) => Value::Array(a.clone()),
        Kind::Object(o) => Value::Object(o.clone()),
        Kind::Reference(r) => Value::Reference(r.clone()),
        _ => crate::call::clone_value(v),
    }
}

/// The handler's copies of the arguments a builtin call sent (a null for
/// a position not sent), all marked as passed, in the call's pooled
/// [`Args`] (empty, with room for eight: `CallBufs::take_args`). A push
/// each, in line: `Vec::extend` of the mapped slice was an out-of-line
/// call (~60 instructions for one argument) and a second loop pushed the
/// flags.
#[inline(always)]
#[allow(clippy::inline_always)] // once per builtin call
pub(crate) fn push_sent_args(args: &mut Args, sent: &[Value]) {
    debug_assert!(args.values.is_empty() && args.passed.is_empty());
    // Each arm pushes its own value: built once and pushed after the
    // match, a value was stored to the stack in two parts (tag, handle)
    // and read back whole (a failed store forward, ~12 cycles an argument).
    for arg in sent {
        match arg.as_opt().map(|v| (v, v.kind())) {
            Some((_, Kind::Str(s))) => args.values.push(Value::Str(s.clone())),
            Some((_, Kind::Array(a))) => args.values.push(Value::Array(a.clone())),
            Some((_, Kind::Object(o))) => args.values.push(Value::Object(o.clone())),
            Some((_, Kind::Reference(r))) => args.values.push(Value::Reference(r.clone())),
            Some((v, _)) => args.values.push(crate::call::clone_value(v)),
            None => args.values.push(Value::Null),
        }
        args.passed.push(true);
    }
}

/// Empties a handler's argument copies front to back, as `Vec::clear`
/// releases them, without a `Drain` (whose out-of-line drop cost ~22
/// instructions a call) and without the out-of-line drop of a scalar.
#[inline(always)]
#[allow(clippy::inline_always)] // once per builtin call
fn release_arg_copies(values: &mut Vec<Value>) {
    for slot in values.iter_mut() {
        if slot.ty_in(
            php_runtime::tymask::UNDEF
                | php_runtime::tymask::NULL
                | php_runtime::tymask::BOOL
                | php_runtime::tymask::LONG
                | php_runtime::tymask::DOUBLE,
        ) {
            continue;
        }
        // A copy whose original the frame still holds is not the last
        // handle: its count is decremented inline (`GC_DELREF`), without
        // the out-of-line drop glue of a `Value` and its dispatch on the
        // tag again (~30 instructions an argument). A last handle (the
        // handler replaced the copy) is left to the glue.
        match std::mem::take(slot).into_owned() {
            Owned::Str(s) => drop(s),
            Owned::Array(a) if a.refcount() > 1 => drop(a),
            Owned::Object(o) if o.refcount() > 1 => drop(o),
            // (No possible root: php-src has no copy, and the frame's own
            // arguments go by `zval_ptr_dtor_nogc`.)
            Owned::Reference(r) if r.refcount() > 1 => drop(php_runtime::Lent::new(r)),
            other => drop(other),
        }
    }
    // Every element is a scalar now and owns nothing: forgotten, where
    // `clear` called the out-of-line drop glue of each one (175,000 calls
    // a request of a framework application).
    crate::vm::forget_released(values, 0);
}

impl Args {
    /// Releases a builtin call's arguments once its handler returned: the
    /// copies of the arguments front to back ([`release_arg_copies`]), the
    /// two vectors back home or to their pools
    /// ([`crate::vm::CallBufs::put_values`]), and the other fields emptied
    /// only when set. Everything is then empty, so the caller forgets the
    /// husk rather than run it through the drop glue: destructuring it by
    /// value moved its fifteen words to another stack slot first, and
    /// `put_val_vec`'s call with a drop call per value and the drop of the
    /// empty named-argument vector cost ~130 instructions of a two-argument
    /// call.
    #[inline(always)]
    #[allow(clippy::inline_always)] // once per builtin call
    pub(crate) fn release_into(&mut self, bufs: &mut crate::vm::CallBufs) {
        self.values.release_in_place();
        bufs.put_values(self.values.take_owned());
        bufs.put_passed(self.passed.take_owned());
        // An empty vector that never allocated owns nothing.
        if self.named.capacity() != 0 {
            drop(std::mem::take(&mut self.named));
        }
        if self.this.is_some() {
            self.this = None;
        }
        if self.called.is_some() {
            self.called = None;
        }
        if self.func.is_some() {
            self.func = None;
        }
    }
}

impl Args {
    /// [`Args::release_into`] of a pooled record
    /// (`crate::vm::CallBufs::take_args`): the copies of the arguments
    /// released front to back, the vectors kept with their capacity, the
    /// other fields emptied only when set.
    #[inline(always)]
    #[allow(clippy::inline_always)] // once per builtin call
    pub(crate) fn release_in_place(&mut self) {
        self.values.release_in_place();
        self.passed.clear();
        if self.named.capacity() != 0 {
            drop(std::mem::take(&mut self.named));
        }
        if self.this.is_some() {
            self.this = None;
        }
        if self.called.is_some() {
            self.called = None;
        }
        if self.func.is_some() {
            self.func = None;
        }
    }
}

impl Args {
    /// Number of arguments.
    pub fn len(&self) -> usize {
        self.values.len()
    }

    /// Whether no argument was passed.
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    /// Argument `n` (dereferenced) if passed.
    pub fn get(&self, n: usize) -> Option<Value> {
        if self.passed.get(n).copied().unwrap_or(false) {
            match self.values.get(n).map(|v| (v, v.kind())) {
                Some((_, Kind::Reference(r))) => Some(r.get()),
                Some((v, _)) => Some(v.clone()),
                None => None,
            }
        } else {
            None
        }
    }

    /// Argument `n` (dereferenced), `Null` if missing.
    pub fn at(&self, n: usize) -> Value {
        match self.values.get(n).map(|v| (v, v.kind())) {
            Some((_, Kind::Reference(r))) => r.get(),
            Some((v, _)) => v.clone(),
            None => Value::Null,
        }
    }

    /// Argument `n` as a borrowed value if passed and not a PHP reference.
    pub fn get_ref(&self, n: usize) -> Option<&Value> {
        if self.passed.get(n).copied().unwrap_or(false) {
            self.values.get(n).filter(|v| !v.is_reference())
        } else {
            None
        }
    }

    /// Whether argument `n` was passed.
    pub fn has(&self, n: usize) -> bool {
        self.passed.get(n).copied().unwrap_or(false)
    }

    /// The reference passed for by-ref argument `n`, borrowed: writing
    /// through it takes no handle whose release would buffer the
    /// reference as a possible GC root (C writes the argument in place).
    pub(crate) fn reference_in_place(&self, n: usize) -> Option<&PhpRef> {
        match self.values.get(n).map(Value::kind) {
            Some(Kind::Reference(r)) => Some(r),
            _ => None,
        }
    }

    /// The reference passed for by-ref argument `n`.
    pub fn reference(&self, n: usize) -> Option<PhpRef> {
        match self.values.get(n).map(Value::kind) {
            Some(Kind::Reference(r)) => Some(r.clone()),
            _ => None,
        }
    }

    /// Writes to by-ref argument `n` (`ZEND_TRY_ASSIGN_REF_*`): the old
    /// value is released as `zval_ptr_dtor()` releases it, a possible GC
    /// root when it stays referenced. The reference is written in place,
    /// with no handle of its own whose release would buffer it.
    pub fn set_ref(&self, n: usize, v: Value) {
        if let Some(r) = self.reference_in_place(n) {
            if crate::typed_refs::has_type_sources(r) {
                crate::typed_refs::defer_typed_arg_write(r.clone(), v);
                return;
            }
            let old = r.replace(v);
            crate::gc::possible_root(&old);
            old.release();
        }
    }

    /// `$this` (panics if missing — only for instance methods).
    pub fn this_obj(&self) -> Obj {
        self.this
            .clone()
            .expect("instance method called without $this")
    }

    /// The function name (for messages).
    pub fn func_name(&self) -> String {
        self.func
            .as_ref()
            .map_or_else(String::new, |f| f.name.to_string_lossy())
    }

    /// [`Args::func_name`] borrowed instead of copied into a new `String`
    /// (a builtin's name is ASCII; one that is not UTF-8 gives `""`): for
    /// the builtins that pass their name along on every call (`count()`,
    /// `array_key_exists()`, ...), where the copy was an allocation and a
    /// UTF-8 scan per call; validated once per builtin
    /// ([`Builtin::name_str`]).
    #[must_use]
    pub fn func_name_str(&self) -> &str {
        self.func.as_ref().map_or("", |f| f.name_str())
    }
}

#[cfg(test)]
mod name_str_tests {
    use super::{ArgPassed, ArgValues, Args, Builtin};
    use crate::{Vm, VmResult};
    use php_runtime::{Value, ZStr};
    use std::rc::Rc;

    fn handler(_: &mut Vm, _: &mut Args) -> VmResult<Value> {
        Ok(Value::Null)
    }

    #[test]
    fn a_builtins_name_is_borrowed_as_str_and_kept() {
        let b = Rc::new(Builtin::from_stub(
            ZStr::from("current"),
            "current(array|object $array): mixed",
            0,
            handler,
        ));
        assert_eq!(b.name_str(), "current");
        // The same buffer the second time.
        assert!(std::ptr::eq(b.name_str(), b.name_str()));
        let args = Args {
            values: ArgValues::default(),
            passed: ArgPassed::default(),
            named: Vec::new(),
            this: None,
            called: None,
            func: Some(Rc::clone(&b)),
        };
        assert_eq!(args.func_name_str(), "current");
        let none = Args { func: None, ..args };
        assert_eq!(none.func_name_str(), "");
        let odd = Builtin::from_stub(ZStr::from(&b"\xff"[..]), "f(): mixed", 0, handler);
        assert_eq!(odd.name_str(), "");
    }
}

#[cfg(test)]
mod plain_call_tests {
    use super::{flags, Args, Builtin, PlainCall};
    use crate::{Vm, VmResult};
    use php_runtime::{Value, ZStr};

    fn handler(_: &mut Vm, _: &mut Args) -> VmResult<Value> {
        Ok(Value::Null)
    }

    fn builtin(stub: &str, fl: u32) -> Builtin {
        let name = stub.split('(').next().unwrap_or_default();
        Builtin::from_stub(ZStr::from(name), stub, fl, handler)
    }

    #[test]
    fn a_variadic_by_reference_parameter_covers_every_later_position() {
        let b = builtin(
            "sscanf(string $string, string $format, mixed &...$vars): array|int|null",
            flags::VARIADIC,
        );
        assert_eq!(b.plain_call_upto(), (PlainCall::Named, 2));
        assert_eq!(b.param_ref_at(2), (true, false));
        assert_eq!(b.param_ref_at(5), (true, false));
    }

    #[test]
    fn accepts_is_empty_when_every_parameter_takes_anything() {
        let b = builtin(
            "var_dump(mixed $value, mixed ...$values): void",
            flags::VARIADIC,
        );
        assert_eq!(b.accepts(), []);
        let b = builtin("array_pop(array &$array): mixed", 0);
        assert_eq!(b.accepts(), []);
        let b = builtin("f($x): mixed", 0);
        assert_eq!(b.accepts(), []);
    }

    #[test]
    fn accepts_has_the_tags_each_type_takes_as_it_is() {
        use super::accept_bit;
        use php_runtime::ZArray;
        let b = builtin(
            "implode(array|string $separator, ?array $array = null): string",
            0,
        );
        let t = b.accepts();
        assert_eq!(t.len(), 2);
        let s = Value::Str(ZStr::from("x"));
        let a = Value::Array(ZArray::new());
        assert_ne!(accept_bit(&s) & t[0], 0);
        assert_ne!(accept_bit(&a) & t[0], 0);
        assert_eq!(accept_bit(&Value::Int(1)) & t[0], 0);
        assert_eq!(accept_bit(&Value::Null) & t[0], 0);
        assert_ne!(accept_bit(&Value::Null) & t[1], 0);
        assert_eq!(accept_bit(&Value::Bool(true)) & t[1], 0);
        let b = builtin("g(int|false $a, iterable $i, mixed $m): bool", 0);
        let t = b.accepts();
        assert_ne!(accept_bit(&Value::Bool(false)) & t[0], 0);
        assert_eq!(accept_bit(&Value::Bool(true)) & t[0], 0);
        assert_eq!(accept_bit(&Value::Float(1.0)) & t[0], 0);
        assert_ne!(accept_bit(&a) & t[1], 0);
        assert_eq!(t[2], u32::MAX);
        let r = Value::Reference(php_runtime::PhpRef::new(Value::Int(1)));
        assert_eq!(accept_bit(&r) & t[0], 0);
        assert_ne!(accept_bit(&r) & t[2], 0);
    }
}
