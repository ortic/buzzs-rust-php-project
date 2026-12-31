// Derived from php-src Zend/zend.c, Zend/zend_execute.c, main/main.c, main/fopen_wrappers.c.
//   (Zend/zend.c, Zend/zend_execute.c) Copyright © Zend Technologies Ltd., a subsidiary company of
//            Perforce Software, Inc., and Contributors.
//   (Zend/zend.c) Authors: Andi Gutmans <andi@php.net>, Zeev Suraski <zeev@php.net>
//   (Zend/zend_execute.c) Authors: Andi Gutmans <andi@php.net>, Zeev Suraski <zeev@php.net>,
//            Dmitry Stogov <dmitry@php.net>
//   (main/main.c, main/fopen_wrappers.c) Copyright © The PHP Group and Contributors.
//   (main/main.c) Authors: Andi Gutmans <andi@php.net>, Rasmus Lerdorf <rasmus@lerdorf.on.ca>,
//            Zeev Suraski <zeev@php.net>
//   (main/fopen_wrappers.c) Authors: Rasmus Lerdorf <rasmus@lerdorf.on.ca>, Jim Winstead <jimw@php.net>
// Rust port: Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// SPDX-License-Identifier: BSD-3-Clause
//! Compiling and running files: the main script, `include`/`require`
//! and `eval`.

use crate::classlink::HandOut;
use crate::compiler::{self, CompileOptions, CompiledUnit, CtConstants};
use crate::opcode::IncludeKind;
use crate::vm::{Frame, FrameKind, RetTarget, Throw, Vm, VmResult};
use php_runtime::Kind;
use php_runtime::{Value, ZStr};
use std::rc::Rc;

mod evals;
mod hoisted;
mod reuse;
pub(crate) use hoisted::{Declared, HoistedFunctions};

pub(crate) use evals::{Asked, EvalCache};

/// The types of constant the compiler substitutes.
const CT_CONSTANT_TYPES: u16 = php_runtime::tymask::UNDEF
    | php_runtime::tymask::NULL
    | php_runtime::tymask::BOOL
    | php_runtime::tymask::LONG
    | php_runtime::tymask::DOUBLE
    | php_runtime::tymask::STRING;

/// The compilation running, whose literals are being recorded
/// ([`ZStr::begin_literal_generation`]); over when dropped.
struct LiteralCompile;

impl Drop for LiteralCompile {
    fn drop(&mut self) {
        ZStr::end_literal_compile();
    }
}

/// Forgets the units kept for reuse by later includes (request shutdown).
pub(crate) fn clear_reused_units() {
    reuse::clear();
}

/// What an include (or `eval()`) made by code on C's ops keeps while it is
/// set up: from resolving the file until its code runs. PHP code may run
/// meanwhile (an error handler, a class loader, a stream wrapper,
/// `__toString()`), and its own includes are set up apart
/// ([`Vm::in_new_include_setup`]), as each has a frame of its own in C; so are
/// a fiber's.
#[derive(Default)]
pub(crate) struct IncludeSetup {
    /// An include is being set up.
    pub(crate) running: bool,
    /// The unit, source and path of the file it read, for its compilation to
    /// C's ops.
    src: Option<(Rc<CompiledUnit>, Rc<[u8]>, ZStr)>,
    /// The parse of the file or `eval()`'d code it compiled
    /// (`Vm::op_include`), with its file name: what its compile to C's ops
    /// takes instead of parsing it again.
    parse: Option<(ZStr, Rc<php_parser::Program>)>,
    /// The frame on C's ops that makes it, when that is a function's: the
    /// next include frame runs with its `$this`, scope and called scope
    /// (`Vm::push_include_frame`) instead of the frame below's.
    ctx: Option<*mut crate::vm_stack::ExecuteData>,
    /// The code such an include runs, when it is on C's ops already (a
    /// cached file): no frame was pushed for it.
    code: Option<(Rc<crate::opcode::Code>, Rc<CompiledUnit>)>,
    /// The value of such an include that ran nothing.
    value: Option<Value>,
}

impl std::fmt::Debug for IncludeSetup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IncludeSetup")
            .field("running", &self.running)
            .finish_non_exhaustive()
    }
}

/// Outcome of compiling source code.
#[derive(Clone, Debug)]
pub enum CompileOutcome {
    Ok(Rc<CompiledUnit>),
    /// A `ParseError` (or thrown `CompileError`) exception was created.
    ParseError(php_runtime::Obj),
    /// A fatal error was reported.
    Fatal,
}

/// A compiled script kept by the VM's own script cache: the unit, with
/// the file's stat stamp ([`ScriptStamp`]) it was compiled from. A hit
/// only stands while the file's stamp is unchanged.
pub(crate) struct CachedScript {
    /// The file's stamp when it was read and compiled.
    stamp: ScriptStamp,
    /// The unit compiled from it.
    unit: Rc<CompiledUnit>,
}

/// What a file's stat says about its contents: its inode, size, and
/// modification and change times to the nanosecond. This cache runs
/// when opcache does not, and without opcache php-src reads the file
/// again at every include, so a rewrite must always be seen: a stamp of
/// the modification time in whole seconds and the size missed a rewrite
/// of the same length within the same second.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ScriptStamp {
    ino: u64,
    size: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

impl ScriptStamp {
    /// The stamp of `md`.
    fn of(md: &std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        ScriptStamp {
            ino: md.ino(),
            size: md.size(),
            mtime: (md.mtime(), md.mtime_nsec()),
            ctime: (md.ctime(), md.ctime_nsec()),
        }
    }
}

impl CachedScript {
    /// Whether the file on disk still has the stamp the unit was
    /// compiled from.
    fn fresh(&self, path: &std::path::Path) -> bool {
        std::fs::metadata(path).is_ok_and(|md| ScriptStamp::of(&md) == self.stamp)
    }
}

/// A hook called when compiling file source (`zend_compile_file` override point).
pub type CompileHookFn = fn(&mut Vm, Rc<[u8]>, &ZStr, bool) -> VmResult<CompileOutcome>;

/// A hook that serves an `include` whose file cannot be opened from a
/// script cache (opcache finds a script by its key before opening the
/// file, so with `opcache.validate_timestamps=0` a deleted file still
/// runs). Returns the cached unit and its path.
pub type CachedIncludeHookFn = fn(&mut Vm, &[u8]) -> VmResult<Option<(ZStr, Rc<CompiledUnit>)>>;

/// A hook asked for a cached unit of an included file before the file is
/// read (by its opened path or raw include name): a script cache serves the
/// include without reading the source, as opcache loads a script before
/// `zend_stream_fixup` reads it. `None` falls back to reading and
/// compiling.
pub type PrecompiledHookFn = fn(&mut Vm, &ZStr) -> VmResult<Option<Rc<CompiledUnit>>>;

/// `persistent_zend_resolve_path`: resolves an include name through a script
/// cache's key table before touching the filesystem, returning the cached
/// script's full path when found without counting a hit.
pub type PrecompiledResolveHookFn = fn(&mut Vm, &ZStr) -> Option<ZStr>;

/// What a script cache's [`QuickIncludeHookFn`] answers.
#[derive(Debug)]
pub enum QuickInclude {
    /// Not answered, and nothing changed: the include takes the usual way.
    No,
    /// An `_once` of a file included before.
    Included,
    /// The cached unit, counted as a hit, and its path among the included
    /// files. It is not installed yet ([`Vm::install_persistent_unit`]):
    /// the VM does it.
    Unit(Rc<CompiledUnit>),
}

/// The usual include of a file a script cache holds, asked before anything
/// else is (the openers, the source filter, the resolver): its name is the
/// path the file was cached under and nothing about it is unusual. The flag
/// tells an `_once`.
pub type QuickIncludeHookFn = fn(&mut Vm, &ZStr, bool) -> QuickInclude;

/// `tsrm_realpath()` as the stream layer implements it, with
/// `CWDG(realpath_cache)`: the real path of an existing file, `None` when
/// it cannot be resolved.
pub type IncludeRealpathFn = fn(&[u8]) -> Option<Vec<u8>>;

/// A pass registered with `zend_optimizer_register_pass`, run on each
/// script opcache optimizes.
pub type OptimizerPassFn = fn(&mut Vm);

thread_local! {
    static OPTIMIZER_PASSES: std::cell::RefCell<Vec<OptimizerPassFn>> = const { std::cell::RefCell::new(Vec::new()) };
    static CACHED_INCLUDE_HOOK: std::cell::Cell<Option<CachedIncludeHookFn>> = const { std::cell::Cell::new(None) };
    static COMPILE_HOOK: std::cell::Cell<Option<CompileHookFn>> = const { std::cell::Cell::new(None) };
    static PRECOMPILED_HOOK: std::cell::Cell<Option<PrecompiledHookFn>> = const { std::cell::Cell::new(None) };
    static PRECOMPILED_RESOLVE_HOOK: std::cell::Cell<Option<PrecompiledResolveHookFn>> = const { std::cell::Cell::new(None) };
    static QUICK_INCLUDE_HOOK: std::cell::Cell<Option<QuickIncludeHookFn>> = const { std::cell::Cell::new(None) };
    static REALPATH_HOOK: std::cell::Cell<Option<IncludeRealpathFn>> = const { std::cell::Cell::new(None) };
    /// Set while compiling a file opened through a stream wrapper other
    /// than `file://` and `phar://`: such source bypasses the compile hook
    /// (opcache's `persistent_compile_file` falls back to the original
    /// `compile_file` for it, bug #64482).
    static UNCACHEABLE_STREAM: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The file about to be compiled was read directly, where C opens it as
    /// a stream (`php_stream_open_for_zend_ex`), which takes a resource
    /// number: taken when the file is compiled, not when a script cache
    /// serves it (opcache does not open a file it has cached).
    static NUMBER_ON_COMPILE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The script cache found a script out of date or gone and dropped it
    /// ([`note_script_discarded`]).
    static SCRIPT_DISCARDED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// See [`take_compiling_include`].
    static COMPILING_INCLUDE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// `ZEND_COMPILE_IGNORE_OTHER_FILES`: while set, the compiler does not
    /// see user functions declared by other files, so the code it produces
    /// does not depend on what happened to be declared before (opcache sets
    /// it for every script it caches; ZendAccelerator.c).
    static IGNORE_OTHER_FILES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Set while [`Vm::compile_source_unoptimized`] compiles: the file
    /// gets no optimizer pass and no opcache dump, whatever the INI says.
    static UNOPTIMIZED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether the file being compiled is the one an include asked for, by a name
/// the script cache was asked to resolve first; the first call of a compile
/// hook answers it, and forgets it. Every other script the hook compiles (the
/// main one, an `auto_prepend_file`, `spl_autoload()`) had no such lookup.
#[must_use]
pub fn take_compiling_include() -> bool {
    COMPILING_INCLUDE.with(|c| c.replace(false))
}

/// `BUZZS_COMPILE_LOG=<file>`: one line per script parsed and compiled from
/// source, `<name>\tcompile`, preceded by `<name>\tdirect: <why>` when the
/// compile hook (opcache) was not asked (eval, an uncacheable stream, no
/// hook). A diagnostic, as `BUZZS_ZEND_OPS_LOG` is.
fn compile_log(filename: &ZStr, what: &str) {
    use std::io::Write as _;
    static LOG: std::sync::OnceLock<Option<std::ffi::OsString>> = std::sync::OnceLock::new();
    let Some(path) = LOG.get_or_init(|| std::env::var_os("BUZZS_COMPILE_LOG")) else {
        return;
    };
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        // One write per line: parallel processes append to one log.
        let line = format!("{}\t{what}\n", filename.to_string_lossy());
        let _ = f.write_all(line.as_bytes());
    }
}

/// `is_stream_path() && !is_cacheable_stream_path()` (ZendAccelerator.c):
/// a `scheme://` name whose wrapper is neither `file` nor `phar`.
fn is_uncacheable_stream_path(name: &[u8]) -> bool {
    let scheme = name
        .iter()
        .take_while(|&&c| c.is_ascii_alphanumeric() || matches!(c, b'+' | b'-' | b'.'))
        .count();
    scheme > 0
        && name[scheme..].starts_with(b"://")
        && !name.starts_with(b"file://")
        && !name.starts_with(b"phar://")
}

/// `CG(function_table)` as the optimizer's dump sees it while compiling a
/// script.
struct DumpTable<'a> {
    functions: &'a crate::class::NameMap<crate::func::Func>,
    /// `CG(class_table)`: only its internal classes are looked at here.
    classes: &'a crate::class::NameMap<Rc<crate::class::Class>>,
    /// The file being compiled: user functions of other files are not
    /// looked at (`ZEND_COMPILE_IGNORE_OTHER_FILES`).
    filename: &'a ZStr,
}

impl compiler::FunctionTable for DumpTable<'_> {
    fn find(&self, lcname: &[u8]) -> Option<compiler::FunctionInfo> {
        match self.functions.get(lcname)? {
            crate::func::Func::User(u) if u.code.filename != *self.filename => None,
            f => Some(compiler::FunctionInfo::of(f)),
        }
    }

    fn preloaded(&self, lcname: &[u8]) -> Option<crate::func::Fun> {
        match self.functions.get(lcname) {
            Some(crate::func::Func::User(u)) if Vm::is_preloaded_name(lcname) => Some(u.clone()),
            _ => None,
        }
    }

    fn param_names(&self, lcname: &[u8]) -> Option<Vec<ZStr>> {
        let f = self.functions.get(lcname)?;
        Some(f.params().iter().map(|p| p.name.clone()).collect())
    }

    fn internal_class(&self, lcname: &[u8]) -> Option<compiler::InternalClass> {
        use crate::class::cflags;
        let c = self.classes.get(lcname)?;
        if c.decl.is_some() {
            return None;
        }
        let m = &c.magic;
        let plain = c.parent.is_none()
            && c.hooks.is_none()
            && matches!(c.internal, crate::class::InternalKind::None)
            && m.construct.is_none()
            && m.destruct.is_none()
            && m.get.is_none()
            && m.set.is_none()
            && m.isset.is_none()
            && c.flags
                & (cflags::INTERFACE
                    | cflags::TRAIT
                    | cflags::ENUM
                    | cflags::ABSTRACT
                    | cflags::NO_NEW)
                == 0;
        Some(compiler::InternalClass {
            name: c.name.clone(),
            plain,
            allow_dynamic: c.flags & cflags::ALLOW_DYNAMIC != 0,
        })
    }
}

/// The user functions and classes of other files a compile sees in
/// `CG(function_table)` and `CG(class_table)` (`zend_compile_ignore_function`,
/// `zend_compile_ignore_class`).
enum OtherFiles {
    /// None: opcache compiles the file (`ZEND_COMPILE_IGNORE_OTHER_FILES`).
    Hidden,
    /// All of them.
    Seen,
    /// All of them, what each lookup found recorded ([`reuse::Lookup`]) for
    /// the include that reuses the unit to check.
    Recorded(Rc<std::cell::RefCell<Vec<reuse::Lookup>>>),
    /// All of them, what the compile of an `eval()` was told recorded
    /// ([`evals::Fact`]) for a later eval of the same code to check.
    Told(Rc<std::cell::RefCell<Vec<evals::Fact>>>),
}

/// Records lookup `l` in `record` (once per name).
fn note_lookup(record: Option<&Rc<std::cell::RefCell<Vec<reuse::Lookup>>>>, l: reuse::Lookup) {
    if let Some(r) = record {
        let mut r = r.borrow_mut();
        if !r.contains(&l) {
            r.push(l);
        }
    }
}

/// The user function `f` as a call bound at compile time knows it
/// (`zend_compile_call`'s `fbc`): nothing for an internal function, or a
/// user one not on C's ops.
fn known_user(f: &crate::func::Func) -> Option<crate::zend_compile::KnownUser> {
    use crate::func::flags;
    let crate::func::Func::User(u) = f else {
        return None;
    };
    let oa = u.code.zend.get()?;
    Some(crate::zend_compile::KnownUser {
        num_args: oa.num_args,
        last_var: oa.last_var,
        t: oa.t,
        ref_params: u.params.iter().map(|p| p.by_ref).collect(),
        variadic: u.params.last().is_some_and(|p| p.variadic),
        call_notice: u.flags & (flags::DEPRECATED | flags::NODISCARD) != 0,
        names: u.params.iter().map(|p| p.name.clone()).collect(),
    })
}

/// What the compiler is told of a class looked up by name
/// ([`crate::zend_compile::ClassLookup`]).
fn class_kind(c: Option<&Rc<crate::class::Class>>) -> u8 {
    match c.map(|c| &c.decl) {
        Some(Some(_)) => crate::zend_compile::CLASS_USER + 1,
        Some(None) => crate::zend_compile::CLASS_INTERNAL,
        None => crate::zend_compile::CLASS_NONE,
    }
}

/// The value of constant `name` of class `c`, an internal class, where the
/// compiler may substitute it ([`crate::zend_compile::ClassConstLookup`]):
/// public, a scalar.
fn known_constant(c: &crate::class::Class, name: &[u8]) -> Option<Value> {
    let cc = c.find_const(name)?;
    if cc.flags & crate::func::flags::VISIBILITY != crate::func::flags::PUBLIC
        || cc.is_case
        || !cc.attributes.is_empty()
    {
        return None;
    }
    let v = cc.value.try_borrow().ok()?.clone()?;
    v.ty_in(CT_CONSTANT_TYPES & !php_runtime::tymask::UNDEF)
        .then_some(v)
}

/// The value of constant `name` of class `c` where a declaration's
/// constant expression substitutes it (`zend_try_ct_eval_class_const` of a
/// class in `CG(class_table)`, [`crate::compiler::ct_eval::CtClassTable`]):
/// public (`zend_verify_ct_const_access`: a private or protected one is
/// never accessible from the class being compiled), not deprecated, not a
/// trait's, not a case, and its value (as evaluated, else as compiled) a
/// scalar or a constant array.
pub(super) fn ct_class_constant(c: &crate::class::Class, name: &[u8]) -> Option<Value> {
    if c.flags & crate::class::cflags::TRAIT != 0 {
        return None;
    }
    let cc = c.find_const(name)?;
    if cc.flags & crate::func::flags::VISIBILITY != crate::func::flags::PUBLIC
        || cc.is_case
        || cc.is_deprecated()
    {
        return None;
    }
    let v = match cc.value.try_borrow().ok()?.clone() {
        Some(v) => v,
        None => match &cc.expr {
            crate::class::ConstExpr::Value(v) => v.clone(),
            // `zend_try_ct_eval_class_const` substitutes the value C's
            // constant holds from startup: computed now (outside the
            // request's heap, as C's `MINIT` makes it).
            crate::class::ConstExpr::Native(f) => php_memlimit::persistent(f),
            crate::class::ConstExpr::Code(_) => return None,
        },
    };
    if !crate::compiler::ct_eval::substitutable(&v) {
        return None;
    }
    crate::compiler::ct_eval::keep_past_request(&v);
    Some(v)
}

/// The method `m` of class `cls` a static call or `new` binds at compile
/// time ([`crate::zend_compile::OtherClassMethods`]).
fn bound_method(cls: &crate::class::Class, m: &[u8]) -> Option<crate::zend_compile::KnownMethod> {
    if m == b"__construct" {
        return crate::zend_compile::known_ctor(cls);
    }
    crate::zend_compile::known_method(cls.find_method(m)?)
}

impl Vm {
    /// Installs a compile hook (`zend_compile_file` override point) for files.
    pub fn set_compile_hook(f: CompileHookFn) {
        COMPILE_HOOK.with(|h| h.set(Some(f)));
    }

    /// Installs the hook asked for a cached unit before an included file
    /// is read ([`PrecompiledHookFn`]).
    pub fn set_precompiled_hook(f: PrecompiledHookFn) {
        PRECOMPILED_HOOK.with(|h| h.set(Some(f)));
    }

    /// Installs the hook resolving include names via a script cache's key
    /// table (`persistent_zend_resolve_path`).
    pub fn set_precompiled_resolve_hook(f: PrecompiledResolveHookFn) {
        PRECOMPILED_RESOLVE_HOOK.with(|h| h.set(Some(f)));
    }

    /// Installs the hook that answers the usual include of a cached file
    /// in one step ([`QuickIncludeHookFn`]).
    pub fn set_quick_include_hook(f: QuickIncludeHookFn) {
        QUICK_INCLUDE_HOOK.with(|h| h.set(Some(f)));
    }

    /// Whether `path` is one of the included files.
    #[must_use]
    pub fn is_included(&self, path: &ZStr) -> bool {
        self.included_set.contains(path)
    }

    /// Adds `path` to the included files; `false` when it was one already.
    pub fn note_included(&mut self, path: &ZStr) -> bool {
        let new = self.included_set.insert(path.clone());
        if new {
            self.included.push(path.clone());
        }
        new
    }

    /// [`Vm::note_included`] of a path whose hash the caller has: the
    /// string is read only to tell it from another path of its chain.
    pub fn note_included_hashed(&mut self, path: &ZStr, hash: u64) -> bool {
        let new = self.included_set.insert_hashed(path, hash);
        if new {
            self.included.push(path.clone());
        }
        new
    }

    /// `zend_optimizer_register_pass`: `pass` runs after opcache's
    /// optimizer on each script it compiles.
    pub fn register_optimizer_pass(pass: OptimizerPassFn) {
        OPTIMIZER_PASSES.with(|p| p.borrow_mut().push(pass));
    }

    /// `zend_optimizer_call_registered_passes`, at the end of
    /// `zend_optimize_script`.
    pub fn call_registered_optimizer_passes(&mut self) {
        let passes = OPTIMIZER_PASSES.with(|p| p.borrow().clone());
        for pass in passes {
            pass(self);
        }
    }

    /// Installs the resolver of included files' opened paths
    /// (`tsrm_realpath()` over the realpath cache). Without one, each
    /// include resolves its path with `realpath(3)`, a `readlink` per
    /// path component.
    pub fn set_include_realpath_hook(f: IncludeRealpathFn) {
        REALPATH_HOOK.with(|h| h.set(Some(f)));
    }

    /// Installs the hook serving includes of unopenable files from a
    /// script cache.
    pub fn set_cached_include_hook(f: CachedIncludeHookFn) {
        CACHED_INCLUDE_HOOK.with(|h| h.set(Some(f)));
    }

    /// Runs `f` with `ZEND_COMPILE_IGNORE_OTHER_FILES` set: compiling then
    /// ignores user functions declared by other files, so the result can
    /// be cached and reused whatever else is declared.
    pub fn with_ignore_other_files<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        let prev = IGNORE_OTHER_FILES.with(|c| c.replace(true));
        let out = f(self);
        IGNORE_OTHER_FILES.with(|c| c.set(prev));
        out
    }

    /// `accelerator_orig_compile_file()`: the plain compile opcache falls
    /// back to for a file it does not cache (blacklisted, newer than
    /// `opcache.file_update_protection`, over `opcache.max_file_size`, from
    /// an uncacheable wrapper). The optimizer runs only on what opcache
    /// caches, so such a file keeps every op and its own line.
    pub fn compile_source_unoptimized(
        &mut self,
        src: Rc<[u8]>,
        filename: &ZStr,
        skip_shebang: bool,
    ) -> VmResult<CompileOutcome> {
        let prev = UNOPTIMIZED.with(|c| c.replace(true));
        let out = self.compile_source_default(src, filename, false, skip_shebang);
        UNOPTIMIZED.with(|c| c.set(prev));
        out
    }

    /// A hash of every compiler input besides the source that changes the
    /// code a file compiles to: options from INI (`zend.assertions`, the
    /// optimization level), which builtins compile to dedicated opcodes,
    /// and the constants substituted at compile time. A cached unit is
    /// reused only under the same fingerprint. `None` when the current
    /// setup must not use cached code at all (user opcode handlers are
    /// installed, or `zend.multibyte` keeps the AST for diagnostics).
    pub fn compile_fingerprint(&mut self) -> Option<u64> {
        use std::hash::{Hash, Hasher};
        let mut h = self.compile_settings_hasher()?;
        self.ct_constants().fingerprint().hash(&mut h);
        Some(h.finish())
    }

    /// The part of [`Vm::compile_fingerprint`] that is not the constants.
    fn compile_settings(&self) -> Option<u64> {
        use std::hash::Hasher;
        Some(self.compile_settings_hasher()?.finish())
    }

    fn compile_settings_hasher(&self) -> Option<std::collections::hash_map::DefaultHasher> {
        use std::hash::Hash;
        if !self.user_opcodes().is_empty() || self.ini.get_bool("zend.multibyte") {
            return None;
        }
        let builtin = |vm: &Self, name: &[u8]| {
            matches!(vm.functions.get(name), Some(crate::func::Func::Builtin(_)))
        };
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.ini.get_long("zend.assertions").hash(&mut h);
        self.optimization_level().hash(&mut h);
        self.ini.get_bool("short_open_tag").hash(&mut h);
        builtin(self, b"sprintf").hash(&mut h);
        builtin(self, b"array_map").hash(&mut h);
        builtin(self, b"strlen").hash(&mut h);
        self.special_builtins().hash(&mut h);
        self.compile_no_builtins.hash(&mut h);
        Some(h)
    }

    /// Whether `include_path` names a wrapper (holds `://`): every include
    /// asks. Remembered for the INI registry's generation, which changes
    /// with every value; the path, which can be long (an application adds
    /// its packages' directories), is only searched when it is another one.
    pub fn include_path_wrapped(&self) -> bool {
        thread_local! {
            static LAST: std::cell::RefCell<(u64, Vec<u8>, bool)> =
                const { std::cell::RefCell::new((u64::MAX, Vec::new(), false)) };
        }
        let generation = self.ini.generation();
        LAST.with(|l| {
            let mut l = l.borrow_mut();
            if l.0 != generation {
                let path = self.ini.get("include_path").unwrap_or_default();
                if path != l.1.as_slice() {
                    php_memlimit::with_script(|| l.1 = path.to_vec());
                    l.2 = path.windows(3).any(|w| w == b"://");
                }
                l.0 = generation;
            }
            l.2
        })
    }

    /// The optimizer passes a file is compiled with: opcache's
    /// `opcache.optimization_level` when opcache optimizes (it is on for
    /// this SAPI, or only the file cache is), else none.
    fn optimization_level(&self) -> u32 {
        if self.opcache_optimizes() && !UNOPTIMIZED.with(std::cell::Cell::get) {
            // A zend_long whose low 32 bits are the passes: `-1` is all.
            u32::try_from(self.ini.get_long("opcache.optimization_level") & 0xFFFF_FFFF)
                .unwrap_or(0)
        } else {
            0
        }
    }

    /// Makes a unit the VM compiled before current, as compiling the file
    /// again would ([`compiler::UnitMeta`]): `CG(rtd_key_counter)` moves on
    /// by the numbers the unit took, and `__COMPILER_HALT_OFFSET__`, the
    /// auto-globals it names and the registration of its declarations are
    /// repeated. Returns `false` (the caller then compiles the file) when
    /// the unit declares anonymous classes named for another counter than
    /// the current one: compiling now names them differently.
    pub fn install_cached_unit(&mut self, unit: &Rc<CompiledUnit>, filename: &ZStr) -> bool {
        let meta = &unit.meta;
        // (An anonymous class takes a number.)
        if unit.anon_end != meta.anon_base {
            let declares_anon = !unit.decls.anon_class_starts.borrow().is_empty();
            if declares_anon && meta.anon_base != self.anon_counter {
                return false;
            }
            self.anon_counter = self
                .anon_counter
                .wrapping_add(unit.anon_end.wrapping_sub(meta.anon_base));
        }
        self.repeat_unit_meta(unit, filename);
        true
    }

    /// Makes a unit opcache keeps current (a persistent script loaded,
    /// `zend_accel_load_script`): its classes keep the names compiling
    /// gave them and `CG(rtd_key_counter)` stays as it is, as nothing is
    /// compiled; `__COMPILER_HALT_OFFSET__`, the auto-globals it names and
    /// the registration of its declarations are repeated.
    pub fn install_persistent_unit(&mut self, unit: &Rc<CompiledUnit>, filename: &ZStr) {
        self.repeat_unit_meta(unit, filename);
    }

    /// What [`Vm::install_cached_unit`] and [`Vm::install_persistent_unit`]
    /// repeat of compiling `unit`, but for the counter.
    fn repeat_unit_meta(&mut self, unit: &Rc<CompiledUnit>, filename: &ZStr) {
        // The usual file did nothing but to declare: known by its first
        // lines.
        let brief = unit.brief();
        if !brief.bare || crate::auto_globals::any_compiled() {
            let meta = &unit.meta;
            for &i in &meta.auto_globals {
                crate::auto_globals::note_compiled_index(i);
            }
            self.activate_compiled_auto_globals();
            if let Some(off) = meta.halt_offset {
                self.ext.halt_offsets.insert(filename.clone(), off);
            }
        }
        if brief.declares {
            self.units.push(unit.clone());
        }
    }

    /// The constants the compiler may substitute (`zend_try_ct_eval_const`,
    /// `can_ct_eval_const` in `Zend/zend_compile.c`): the internal (not
    /// user-defined) constants with a scalar value that are not deprecated.
    /// Built once per request and rebuilt only when internal or deprecated
    /// constants are added or removed.
    pub(crate) fn ct_constants(&mut self) -> CtConstants {
        // (The VM's, not of the script being compiled.)
        php_memlimit::lasting(|| self.ct_constants_here())
    }

    fn ct_constants_here(&mut self) -> CtConstants {
        let key = (
            self.constants.version(),
            self.deprecated_constants.version(),
        );
        if let Some((k, c)) = &self.ct_constants {
            if *k == key {
                return c.clone();
            }
        }
        // A request nearly always lists what the last one did: then the table
        // stays the one it was, and with it the fingerprint taken of it, a
        // sort and a hash of all its names that every request storing or
        // loading a cached script asks for.
        let listed = self.constants.iter();
        let listed = listed.filter(|(_, v)| v.ty_in(CT_CONSTANT_TYPES));
        let without = self.user_constants.iter();
        let without = without.chain(self.deprecated_constants.keys());
        let c = match self.ct_constants.take() {
            Some((_, last)) if last.are_those_of(listed, without.clone()) => last,
            _ => {
                // Cloning the table copies its layout without rehashing the
                // 2 700 internal constants one by one; the few non-scalar,
                // user-defined and deprecated names are then removed.
                let mut table = self.constants.inner().clone();
                table.retain(|_, v| v.ty_in(CT_CONSTANT_TYPES));
                for name in without {
                    table.remove(name);
                }
                CtConstants::new(table)
            }
        };
        self.ct_constants = Some((key, c.clone()));
        c
    }

    /// Parses source with current INI and mbstring request settings.
    ///
    /// For eval, Zend scans in the effective internal encoding and bypasses
    /// Unicode detection. Files use `zend.script_encoding` and BOM detection.
    pub fn parse_source(
        &self,
        src: &[u8],
        is_eval: bool,
        skip_shebang: bool,
    ) -> Result<php_parser::Program, php_parser::ParseError> {
        let opts = php_parser::ParseOptions {
            short_open_tag: self.ini.get_bool("short_open_tag"),
            start_in_scripting: is_eval,
            skip_shebang,
            multibyte: self.ini.get_bool("zend.multibyte")
                && self.script_encoding_provider.is_some(),
            ..Default::default()
        };
        let Some(provider) = self.script_encoding_provider.filter(|_| opts.multibyte) else {
            return php_parser::parse(src, &opts);
        };
        let current = provider(self);
        let script_encodings: Vec<_> = if is_eval {
            current.options.internal_encoding.into_iter().collect()
        } else {
            current.script_encodings
        };
        let encoding = php_parser::ScriptEncodingOptions {
            script_encodings: &script_encodings,
            detect_unicode: !is_eval && self.ini.get_bool("zend.detect_unicode"),
            precision: usize::try_from(self.ini.get_long("precision")).unwrap_or(14),
            ..current.options
        };
        php_parser::parse_with_encoding(src, &opts, &encoding)
    }

    /// Compiles a file read directly from disk ([`NUMBER_ON_COMPILE`]).
    fn compile_read_file(&mut self, src: Rc<[u8]>, path: &ZStr) -> VmResult<CompileOutcome> {
        NUMBER_ON_COMPILE.with(|c| c.set(true));
        let r = self.compile_source(src, path, false, true);
        NUMBER_ON_COMPILE.with(|c| c.set(false));
        r
    }

    /// Parses and compiles source code, calling the compile hook for files.
    pub(crate) fn compile_source(
        &mut self,
        src: Rc<[u8]>,
        filename: &ZStr,
        is_eval: bool,
        skip_shebang: bool,
    ) -> VmResult<CompileOutcome> {
        let uncacheable = !is_eval && UNCACHEABLE_STREAM.with(|c| c.replace(false));
        if !is_eval && !uncacheable {
            if let Some(hook) = COMPILE_HOOK.with(|h| h.get()) {
                return hook(self, src, filename, skip_shebang);
            }
        }
        compile_log(
            filename,
            if is_eval {
                "direct: eval"
            } else if uncacheable {
                "direct: uncacheable stream"
            } else {
                "direct: no compile hook"
            },
        );
        self.compile_source_default(src, filename, is_eval, skip_shebang)
    }

    /// Parses and compiles source code with the default compiler pipeline.
    ///
    /// The source comes as the `Rc` the compiled unit keeps, so the caller's
    /// buffer is released before parsing and a large include is not held
    /// twice while its AST is alive.
    pub fn compile_source_default(
        &mut self,
        src: Rc<[u8]>,
        filename: &ZStr,
        is_eval: bool,
        skip_shebang: bool,
    ) -> VmResult<CompileOutcome> {
        compile_log(filename, "compile");
        // The script cache compiles this file to C's ops next, from this
        // compile's parse ([`Vm::keep_next_parse_for_cache`]).
        let keep_for_cache = std::mem::take(&mut self.keep_parse_for_cache) && !is_eval;
        if keep_for_cache {
            self.cache_parse = None;
        }
        // An include or `eval()` from code on C's ops compiles the code to
        // C's ops next, from this compile's parse.
        let keep_for_zend = self.include_setup.running;
        if keep_for_zend {
            self.include_setup.parse = None;
        }
        if NUMBER_ON_COMPILE.with(|c| c.replace(false)) && !is_eval {
            let _ = php_runtime::Resource::take_number();
        }
        // A file compiled before in this request, from the same bytes and
        // with the same compiler inputs, is not compiled again (see
        // `reuse`). opcache, when it caches the request's scripts, is the
        // cache instead.
        let ignore_other_files = !is_eval && IGNORE_OTHER_FILES.with(std::cell::Cell::get);
        let reuse =
            !is_eval && reuse::compiled_before(filename.as_bytes()) && !self.opcache_optimizes();
        if reuse {
            if let Some(unit) = self.reuse_unit(&src, filename, skip_shebang, ignore_other_files) {
                return Ok(CompileOutcome::Ok(unit));
            }
        }
        // Each string this parse-compile interns is recorded under a
        // generation, so its literals can be made permanent when the unit
        // is registered with the VM (see the `Vm::units` push below and
        // `ZStr::permanentize_literals`). The generation opens before the
        // parse: an AST string is interned there, and the compiled pools
        // dedupe to the same blocks, so both need recording.
        let gen = ZStr::begin_literal_generation();
        let compiling = LiteralCompile;
        if !is_eval {
            php_memlimit::note_loading();
        }
        // (What the compile leaves allocated is what keeping its unit costs.)
        let usage_before = reuse.then(php_memlimit::usage);
        // (The tree is the request's, though the script may be kept.)
        let parsed = php_memlimit::as_request(|| self.parse_source(&src, is_eval, skip_shebang));
        let program = match parsed {
            Ok(p) => p,
            Err(e) => {
                for w in &e.warnings {
                    let level = match w.level {
                        php_parser::ast::DiagnosticLevel::CompileWarning => 128,
                        php_parser::ast::DiagnosticLevel::Deprecated => 8192,
                        php_parser::ast::DiagnosticLevel::Warning => 2,
                    };
                    self.error_at(level, &w.message, filename, w.line)?;
                }
                return match e.kind {
                    php_parser::ErrorKind::Parse => {
                        let o = self.create_exception("ParseError", &e.message, 0)?;
                        self.set_exc_prop(&o, "file", Value::Str(filename.clone()));
                        self.set_exc_prop(&o, "line", Value::Int(i64::from(e.line)));
                        Ok(CompileOutcome::ParseError(o))
                    }
                    // `zend_throw_exception(zend_ce_compile_error, ...)`
                    // during parsing (bug75218).
                    php_parser::ErrorKind::Compile if e.thrown => {
                        let o = self.create_exception("CompileError", &e.message, 0)?;
                        self.set_exc_prop(&o, "file", Value::Str(filename.clone()));
                        self.set_exc_prop(&o, "line", Value::Int(i64::from(e.line)));
                        Ok(CompileOutcome::ParseError(o))
                    }
                    php_parser::ErrorKind::Compile => {
                        self.report_compile_error(&e.message, filename, e.line, false);
                        Ok(CompileOutcome::Fatal)
                    }
                };
            }
        };
        let mut opts = CompileOptions {
            filename: filename.clone(),
            is_eval,
            eval_class: None,
            assertions: self.ini.get_long("zend.assertions"),
            eval_parent: None,
            closure_name: None,
            strict_types: false,
            sprintf_builtin: matches!(
                self.functions.get(b"sprintf".as_slice()),
                Some(crate::func::Func::Builtin(_))
            ),
            array_map_builtin: matches!(
                self.functions.get(b"array_map".as_slice()),
                Some(crate::func::Func::Builtin(_))
            ),
            strlen_builtin: matches!(
                self.functions.get(b"strlen".as_slice()),
                Some(crate::func::Func::Builtin(_))
            ),
            special_builtins: self.special_builtins(),
            no_builtins: self.compile_no_builtins,
            precision: Some(self.precision),
            anon_base: self.anon_counter,
            ct_constants: Some(self.ct_constants()),
            stack_limit: self.compile_stack_limit(),
            user_opcodes: self.user_opcodes(),
            // opcache optimizes the scripts it caches (`zend_optimize_script`
            // from `persistent_compile_file`); eval'd code is compiled by
            // `zend_compile_string`, which it does not hook, and runs as
            // compiled. The ops this compile makes are never run (C's ops
            // are, compiled next): optimizing them is work nothing uses,
            // except the dump `opcache.opt_debug_level` asks for, which
            // shows them as the optimizer left them (`zend_optimize_script`
            // dumps after its passes: the implicit `RETURN null` after a
            // final `return` is gone).
            optimization_level: if !is_eval && self.opcache_dumps() {
                self.optimization_level()
            } else {
                0
            },
            body_class_consts: Vec::new(),
        };
        // What an eval that may be kept (`evals`) has substituted.
        let asked_constants = is_eval.then(|| {
            let (table, log) = self.ct_constants().recording();
            opts.ct_constants = Some(table);
            log
        });
        let anon_base = self.anon_counter;
        let halt_compiler_offset = program.halt_compiler_offset;
        // `opcache.opt_debug_level` & `ZEND_DUMP_AFTER_OPTIMIZER`: opcache
        // dumps each script it compiles (`zend_optimize_script`); eval'd
        // code is not cached.
        let dump_src = (!is_eval && self.opcache_dumps()).then(|| src.clone());
        // A multibyte script's AST is kept for the semantic text of
        // diagnostics; any other is released statement by statement while
        // it compiles. The compiler sees the function table as it stands
        // (`CG(function_table)`), for the `fbc` of calls by name.
        // `ZEND_COMPILE_IGNORE_OTHER_FILES`: a user function is seen only
        // if this file declared it (`zend_compile_ignore_function`). A file
        // that may be reused has its lookups recorded.
        let kept_src = reuse.then(|| src.clone());
        // The bytes a warning-time conversion compiles again (below); an
        // `Rc` clone, so it costs a refcount.
        let warn_src = src.clone();
        let multibyte = program.multibyte;
        // (Not for a file only this request may keep: made for the script
        // cache, its literals would never be freed, and each include of a
        // file too large to keep compiles them again.)
        let for_cache = !is_eval && (keep_for_cache || ignore_other_files);
        // Other files' user functions and classes are seen unless opcache
        // compiles the file (`ZEND_COMPILE_IGNORE_OTHER_FILES`). A unit that
        // may be reused records what each lookup found, for the include
        // that reuses it to check.
        let record = reuse.then(|| Rc::new(std::cell::RefCell::new(Vec::new())));
        let told = is_eval.then(|| Rc::new(std::cell::RefCell::new(Vec::new())));
        let other_files = match (&record, &told) {
            _ if keep_for_cache || ignore_other_files => OtherFiles::Hidden,
            (Some(r), _) => OtherFiles::Recorded(r.clone()),
            (None, Some(t)) => OtherFiles::Told(t.clone()),
            (None, None) => OtherFiles::Seen,
        };
        let compiled = self
            .compile_source_standalone(&program, &src, filename, &opts, for_cache, other_files)
            .unwrap_or_else(|| {
                let line = crate::zend_compile::unsupported_line();
                Err(compiler::CompileError::new(
                    format!(
                        "Unsupported syntax in compiler ({}): {}",
                        crate::zend_compile::unsupported_site(),
                        crate::zend_compile::unsupported_what()
                    ),
                    line,
                    Vec::new(),
                ))
            });
        drop(compiling);
        if let (Some(asked), Some(told)) = (asked_constants, told) {
            self.eval_asked = Some(evals::Asked {
                constants: asked.take(),
                facts: told.take(),
            });
        }
        let need_zend_parse =
            keep_for_zend && !compiled.as_ref().is_ok_and(|u| u.main.code.zend.is_set());
        let kept = (multibyte || keep_for_cache || need_zend_parse).then_some(program);
        let lookups = record.map(|r| r.take());
        let auto_globals = self.activate_compiled_auto_globals();
        let unit = match compiled {
            Ok(mut u) => {
                self.anon_counter = u.anon_end;
                u.meta = compiler::UnitMeta {
                    anon_base,
                    halt_offset: halt_compiler_offset.map(|off| i64::try_from(off).unwrap_or(0)),
                    auto_globals,
                    delayed_binding: for_cache,
                };
                u
            }
            Err(e) => {
                // `compile_file` records the diagnostics of a compilation;
                // a fatal error emits them first, with the user error
                // handler disabled (Zend/zend.c, "Emit any delayed error
                // before handling fatal error").
                if is_eval {
                    for (level, msg, line) in &e.warnings {
                        self.error_at(*level, msg, filename, *line)?;
                    }
                } else {
                    self.emit_warnings_without_handler(&e.warnings, filename);
                }
                self.report_compile_error(&e.message, filename, e.line, e.is_parse);
                if !is_eval {
                    // A file's compilation registers hoisted functions,
                    // early bindings and class aliases as it goes: those
                    // registrations outlive the fatal error, so the
                    // strings interned for them must not go with it.
                    ZStr::permanentize_literals(gen);
                }
                return Ok(CompileOutcome::Fatal);
            }
        };
        if let Some(off) = halt_compiler_offset {
            self.ext
                .halt_offsets
                .insert(filename.clone(), i64::try_from(off).unwrap_or(0));
        }
        if let Some(program) = kept {
            let program = Rc::new(program);
            if keep_for_cache {
                self.cache_parse = Some((filename.clone(), program.clone()));
            }
            if keep_for_zend {
                self.include_setup.parse = Some((filename.clone(), program.clone()));
            }
            if multibyte {
                self.parsed_sources
                    .borrow_mut()
                    .insert(filename.clone(), program);
            }
        }
        let unit = Rc::new(unit);
        if declares_anything(&unit) {
            // This unit is registered with the VM and outlives the request
            // scope (`Vm::units`): hand the strings its compilation interned
            // to the permanent table before anything can free them.
            ZStr::permanentize_literals(gen);
            php_memlimit::lasting(|| self.units.push(unit.clone()));
        }
        if let (Some(src), Some(lookups)) = (kept_src, lookups) {
            let compiled = usage_before.map_or(0, |u| php_memlimit::usage().saturating_sub(u));
            self.keep_unit(
                &src,
                filename,
                skip_shebang,
                ignore_other_files,
                &unit,
                lookups,
                compiled,
            );
        }
        // `opcache.opt_debug_level`: the op arrays as the optimizer finds
        // and leaves them. php-src dumps from the optimizer, which runs
        // when the script is cached, and only then emits the diagnostics
        // it recorded while the file compiled (`persistent_compile_file`:
        // `cache_script_in_shared_memory()`, then
        // `zend_emit_recorded_errors()`). A file that redeclares a function
        // fails to compile there, so nothing is dumped.
        if let Some(src) = dump_src {
            if !self.hoisted_function_conflict(&unit) {
                self.opcache_dump(&unit, &src, halt_compiler_offset, filename);
            }
        }
        if is_eval {
            for (level, msg, line) in &unit.warnings {
                self.error_at(*level, msg, filename, *line)?;
            }
        } else if let Err(t) = self.emit_compile_warnings(&unit, filename) {
            // A compile warning whose handler throws does not abort the
            // compilation (Zend/zend.c, `zend_error_zstr_at`): php-src
            // still builds the file's op arrays and binds its functions,
            // and the pending exception unwinds to the caller's `catch`,
            // so the file's functions still run (GH-17422/002). The
            // conversion below normally runs from `zend_include_op_array`
            // only after this returns `Ok`, so it happens here too, before
            // the exception propagates.
            if matches!(t, Throw::Exception(_)) && !unit.main.code.zend.is_set() {
                let Some(c) =
                    self.zend_compile_file(&warn_src, filename, &unit, false, None, false)
                else {
                    return Err(Throw::Fatal);
                };
                if crate::zend_execute::build_unit_op_array(self, c, filename, Some(&unit))
                    .is_none()
                {
                    return Err(Throw::Fatal);
                }
            }
            return Err(t);
        }
        Ok(CompileOutcome::Ok(unit))
    }

    /// `accel_sapi_is_cli()`: the CLI and phpdbg, the SAPIs whose opcache
    /// `opcache.enable_cli` switches. The web SAPIs (`cli-server`,
    /// `cgi-fcgi`, `fpm-fcgi`, `apache2handler`) need `opcache.enable` alone.
    pub fn sapi_is_cli(&self) -> bool {
        self.constants.get(b"PHP_SAPI".as_slice()).is_none_or(
            |v| matches!(v.kind(), Kind::Str(s) if matches!(s.as_bytes(), b"cli" | b"phpdbg")),
        )
    }

    /// opcache compiles (and optimizes) this request's scripts: it is on
    /// for this SAPI (`accel_startup()` stops at "Opcode Caching is
    /// disabled for CLI" whatever `opcache.file_cache_only` says).
    fn opcache_optimizes(&self) -> bool {
        self.ini.get_bool("opcache.enable")
            && (!self.sapi_is_cli() || self.ini.get_bool("opcache.enable_cli"))
    }

    /// `opcache.opt_debug_level` asks for the op arrays of the scripts
    /// opcache optimizes (`ZEND_DUMP_BEFORE_OPTIMIZER`,
    /// `ZEND_DUMP_AFTER_OPTIMIZER` and the DFA bits).
    pub(crate) fn opcache_dumps(&self) -> bool {
        self.opcache_optimizes()
            && !UNOPTIMIZED.with(std::cell::Cell::get)
            && self.ini.get_long("opcache.opt_debug_level")
                & (compiler::optimizer::dump::DUMP_BEFORE_OPTIMIZER
                    | compiler::optimizer::dump::DUMP_AFTER_OPTIMIZER
                    | compiler::optimizer::dump::DUMP_BEFORE_DFA_PASS
                    | compiler::optimizer::dump::DUMP_AFTER_DFA_PASS)
                != 0
    }

    /// Writes the optimizer's dump of `unit`, compiled from `src` of file
    /// `filename`, to stderr (`zend_optimize_script` when opcache caches
    /// the script).
    pub(crate) fn opcache_dump(
        &mut self,
        unit: &CompiledUnit,
        src: &[u8],
        halt_compiler_offset: Option<usize>,
        filename: &ZStr,
    ) {
        let level = u32::try_from(self.ini.get_long("opcache.optimization_level") & 0xFFFF_FFFF)
            .unwrap_or(0);
        let functions = &self.functions;
        let table = DumpTable {
            functions,
            classes: &self.classes,
            filename,
        };
        let internal = |lc: &[u8]| match functions.get(lc) {
            Some(crate::func::Func::Builtin(b)) => (b.flags, b.return_type.clone()),
            _ => (0, None),
        };
        let end = compiler::optimizer::dump::main_line_end(src, halt_compiler_offset);
        let debug = self.ini.get_long("opcache.opt_debug_level");
        // `zend_optimize` dumps the op arrays it is about to optimize, the
        // DFA pass each one while it optimizes them, and
        // `zend_optimize_script` the result.
        let dfa =
            compiler::optimizer::dump::dump_unit_dfa(unit, &table, &internal, level, end, debug);
        let dumps = compiler::optimizer::dump::dump_unit_entries(
            unit, &table, &internal, level, end, debug,
        );
        let out = if Vm::is_preloading() {
            // Written with the `$PRELOAD$` script when the preload ends
            // (`Vm::finish_preload`).
            compiler::optimizer::dump::keep_preload_dump(dumps);
            dfa
        } else {
            dumps.join(&dfa, level)
        };
        self.flush_stdout();
        let _ = std::io::Write::write_all(&mut std::io::stderr(), &out);
    }

    /// Emits the diagnostics recorded while compiling a file
    /// (`zend_emit_recorded_errors` after `compile_file`, or opcache's
    /// replay of a cached script's warnings).
    ///
    /// php-src binds a file's top-level functions while it compiles, so:
    /// - a function that is already declared (or declared twice in the
    ///   file) is a compile-time fatal error, before which the recorded
    ///   diagnostics are emitted with the user error handler disabled;
    /// - an exception thrown by the user error handler leaves the file's
    ///   functions and early-bound classes declared, though the file does
    ///   not run (GH-17422).
    pub fn emit_compile_warnings(&mut self, unit: &CompiledUnit, filename: &ZStr) -> VmResult<()> {
        if unit.warnings.is_empty() {
            return Ok(());
        }
        if self.hoisted_function_conflict(unit) {
            self.emit_warnings_without_handler(&unit.warnings, filename);
            return Ok(());
        }
        for (level, msg, line) in &unit.warnings {
            if let Err(t) = self.error_at(*level, msg, filename, *line) {
                if matches!(t, Throw::Exception(_)) {
                    self.declare_hoisted(unit)?;
                }
                return Err(t);
            }
        }
        Ok(())
    }

    /// Whether declaring `unit`'s hoisted functions would fail with
    /// "Cannot redeclare function".
    fn hoisted_function_conflict(&self, unit: &CompiledUnit) -> bool {
        let funcs = unit.decls.functions.borrow();
        let mut seen: Vec<ZStr> = Vec::new();
        for &i in &unit.hoisted_functions {
            let Some(f) = funcs.get(i as usize) else {
                continue;
            };
            let lc = f.name.to_ascii_lowercase();
            if self.functions.contains_key(&lc) || seen.contains(&lc) {
                return true;
            }
            seen.push(lc);
        }
        false
    }

    /// Emits diagnostics with the user error handler disabled, as php-src
    /// does for the recorded ones before a fatal error.
    #[cold]
    fn emit_warnings_without_handler(&mut self, warnings: &[(i64, String, u32)], filename: &ZStr) {
        if warnings.is_empty() {
            return;
        }
        let handlers = std::mem::take(&mut self.error_handlers);
        for (level, msg, line) in warnings {
            let _ = self.error_at(*level, msg, filename, *line);
        }
        self.error_handlers = handlers;
    }

    /// Declares the hoisted functions and classes of a unit.
    pub(crate) fn declare_hoisted(&mut self, unit: &CompiledUnit) -> VmResult<()> {
        // The usual files: one named class, or nothing to declare.
        let brief = unit.brief();
        if let Some(d) = &brief.class {
            return self.declare_hoisted_one(unit, d, brief.hoisted);
        }
        if !brief.declares {
            return Ok(());
        }
        if !unit.hoisted_functions.is_empty() {
            // The table grows once for the file (`zend_hash_extend` in
            // `zend_accel_load_script`), not entry by entry, and the
            // function-table version moves once: nothing reads it while
            // the file's functions go in.
            self.functions.reserve(unit.hoisted_functions.len());
            let r = self.declare_hoisted_functions(unit);
            crate::func::bump_func_table_version();
            r?;
        }
        if unit.decls.classes.borrow().is_empty() {
            return Ok(());
        }
        // The classes this file brings (not declared before it; an
        // anonymous class is named when it is declared), and where its
        // classes start in the declaration order.
        let start = self.class_order.len();
        // One named class: the steps below for it alone.
        if let [d] = unit.decls.classes.borrow().as_slice() {
            if d.flags & crate::class::cflags::ANON == 0 {
                return self.declare_hoisted_one(unit, d, !unit.hoisted_classes.is_empty());
            }
        }
        let fresh = {
            let decls = unit.decls.classes.borrow();
            DeclSet::new(decls.len(), |i| {
                decls
                    .get(i)
                    .is_some_and(|d| !self.classes.contains_key(&d.lc_name))
            })
        };
        // `zend_compile_class_decl()` binds each class as it compiles it,
        // in the file's order, if what it needs is declared by then: one
        // pass. A file opcache compiled (`ZEND_COMPILE_DELAYED_BINDING`)
        // leaves out of it the classes whose parent another file declared
        // (`zend_compile_ignore_class`), and binds, before it runs, the
        // classes with a parent left unbound whose parent is declared by
        // then (`zend_accel_do_delayed_early_binding`): a second pass, in
        // the file's order. A class neither binds is declared when its
        // statement runs.
        let delayed = unit.meta.delayed_binding;
        for pass in 0..=u8::from(delayed) {
            for &i in &unit.hoisted_classes {
                // Borrowed, not cloned: a clone writes the declaration's
                // count, which copies its page into a php-fpm worker that
                // inherited the compiled file. Only the compiler of this
                // file adds to its table, and it is done.
                let decls = unit.decls.classes.borrow();
                let d = &decls[i as usize];
                if self.classes.contains_key(&d.lc_name) {
                    continue;
                }
                let elsewhere = delayed && self.parent_ignored_by_compile(d);
                let now = if pass == 0 {
                    !elsewhere
                } else {
                    d.parent.is_some()
                };
                // Early binding; errors surface when the declaration runs.
                if now {
                    self.try_early_bind(d)?;
                }
            }
        }
        self.link_unbound_anon_classes(unit)?;
        self.order_unit_classes(unit, start, &fresh);
        Ok(())
    }

    /// Binds `d` before its file runs if it can be: whether it did. A
    /// class an earlier request bound so, with the classes it was bound
    /// with there again, is bound without asking anew.
    fn try_early_bind(&mut self, d: &Rc<crate::class::ClassDecl>) -> VmResult<bool> {
        if self.declare_kept(d, true).is_some() {
            return Ok(true);
        }
        let Some(asked) = self.early_bind_asked(d) else {
            return Ok(false);
        };
        let bound = self.bind_early(d)?;
        if bound {
            asked.keep(d);
        }
        Ok(bound)
    }

    /// `zend_compile_ignore_class()` of `d`'s parent while opcache compiles
    /// `d`'s file (`ZEND_COMPILE_IGNORE_OTHER_FILES`): a user class of
    /// another file, or an internal class when a file cache may keep the
    /// script (`ZEND_COMPILE_IGNORE_INTERNAL_CLASSES`).
    fn parent_ignored_by_compile(&self, d: &crate::class::ClassDecl) -> bool {
        let Some(parent) = d.parent.as_ref().and_then(|p| self.find_class_named(p)) else {
            return false;
        };
        match &parent.decl {
            Some(pd) => pd.filename != d.filename,
            None => self
                .ini
                .get("opcache.file_cache")
                .is_some_and(|v| !v.is_empty()),
        }
    }

    /// Binds `d` before its file runs; whether it did (what it throws is
    /// thrown again when its declaration runs).
    fn bind_early(&mut self, d: &Rc<crate::class::ClassDecl>) -> VmResult<bool> {
        let saved = self.frames.len();
        let r = self.declare_class(d, false);
        self.frames.truncate(saved);
        match r {
            Ok(_) => Ok(true),
            Err(Throw::Exception(_)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// [`Vm::declare_hoisted`] for a file whose one class is `d`, not
    /// anonymous: bound early if it is `hoisted` and can be, else listed in
    /// its place in the declaration order (see [`Vm::order_unit_classes`]).
    fn declare_hoisted_one(
        &mut self,
        unit: &CompiledUnit,
        d: &Rc<crate::class::ClassDecl>,
        hoisted: bool,
    ) -> VmResult<()> {
        let start = self.class_order.len();
        // (Then its name alone was added to the order.)
        if hoisted && self.declare_kept(d, true).is_some() {
            return Ok(());
        }
        if self.classes.contains_key(&d.lc_name) {
            return Ok(());
        }
        if hoisted {
            self.try_early_bind(d)?;
        }
        match self.class_order.get(start..) {
            Some([n]) if *n == d.lc_name => {}
            Some([]) => {
                self.class_order.push(d.lc_name.clone());
                crate::classlink::note_order_placeholder(Rc::as_ptr(d) as usize, start);
            }
            // (The binding declared more.)
            _ => self.order_unit_classes(unit, start, &DeclSet::new(1, |_| true)),
        }
        Ok(())
    }

    /// The file's hoisted functions into the function table, for
    /// [`Vm::declare_hoisted`] (which moves the table's version once
    /// after them, also when one is a redeclaration).
    fn declare_hoisted_functions(&mut self, unit: &CompiledUnit) -> VmResult<()> {
        let start = self.functions.len();
        let done = self.declare_functions_again(unit);
        let functions = unit.decls.functions.borrow();
        for &i in &unit.hoisted_functions[done..] {
            let f = functions[i as usize].clone();
            let lc = f.name.to_ascii_lowercase();
            // One probe of the table (`zend_hash_add_ptr`) for a function
            // not declared yet; the observer, when there is one, is told
            // before the function is in the table, as below.
            if !self.observer.enabled {
                if let crate::name_map::Entry::Vacant(v) = self.functions.entry(lc.clone()) {
                    v.insert(crate::func::Func::User(f));
                    continue;
                }
            }
            if let Some(existing) = self.functions.get(&lc) {
                // A preloaded script included again: its preloaded
                // functions are not declared again.
                if self.is_preloaded_function(&f) {
                    continue;
                }
                let msg = match existing {
                    crate::func::Func::User(u) => format!(
                        "Cannot redeclare function {}() (previously declared in {}:{})",
                        f.name, u.code.filename, u.line_start
                    ),
                    crate::func::Func::Builtin(_) => {
                        format!("Cannot redeclare function {}()", f.name)
                    }
                };
                self.report_compile_error(&msg, &f.code.filename, f.line_start, false);
                return Err(Throw::Fatal);
            }
            self.observer_declared(&lc, false);
            self.functions.insert(lc, crate::func::Func::User(f));
        }
        self.note_declared(unit, start);
        Ok(())
    }

    /// The file's anonymous classes with no parent, interface or trait
    /// (and no property hook whose variance waits on a class), which
    /// `zend_compile_class_decl()` links as it compiles them ("link
    /// unbound simple class"): they are declared before the file runs,
    /// listed by `get_declared_classes()` whether or not their `new class`
    /// ever runs, without the class-linked observer notification. The
    /// others are linked by their first `new class`
    /// ([`Vm::declare_anon_class`]).
    fn link_unbound_anon_classes(&mut self, unit: &CompiledUnit) -> VmResult<()> {
        let simple: Vec<Rc<crate::class::ClassDecl>> = unit
            .decls
            .classes
            .borrow()
            .iter()
            .filter(|d| {
                d.flags & crate::class::cflags::ANON != 0
                    && d.parent.is_none()
                    && d.interfaces.is_empty()
                    && d.traits.is_empty()
            })
            .cloned()
            .collect();
        for d in simple {
            if self.bound_decls.contains_key(&(Rc::as_ptr(&d) as usize))
                || self.classes.contains_key(&d.lc_name)
                || !self.can_early_bind(&d)
            {
                continue;
            }
            let quiet = std::mem::replace(&mut self.observer.quiet_link, true);
            let r = self.declare_class(&d, true);
            self.observer.quiet_link = quiet;
            if let Err(e) = r {
                match e {
                    Throw::Fatal | Throw::Exit | Throw::FiberSuspend => return Err(e),
                    // Raised again when its `new class` runs.
                    Throw::Exception(_) => {}
                }
            }
        }
        Ok(())
    }

    /// Puts the file's classes in the declaration order in the order the
    /// file declares them, as php-src's class table has them:
    /// `zend_compile_class_decl()` adds every class of a file when its
    /// declaration has been compiled, one it does not bind there (a
    /// parent declared later, interfaces, traits, a declaration inside a
    /// condition or a function) under its runtime-definition key, whose
    /// bucket the binding (`zend_bind_class_in_slot()`, at the statement
    /// or in `zend_do_delayed_early_binding()`) renames in place. So
    /// `get_declared_classes()` lists `class A implements I {}` before the
    /// classes of a file required after it, whenever A is bound.
    ///
    /// A class not bound yet holds its place with its name until its
    /// statement declares it ([`Vm::declare_class_stmt`]; a name that is
    /// never bound is no class and is listed nowhere); what else was
    /// declared meanwhile follows. `fresh` are the unit's declarations
    /// this include brings, `start` is where the order stood before it.
    fn order_unit_classes(&mut self, unit: &CompiledUnit, start: usize, fresh: &DeclSet) {
        let decls = unit.decls.classes.borrow();
        let sorted = compile_order(&decls);
        let at = |k: usize| sorted.as_ref().map_or(k, |o| o[k]);
        // The usual case of a file whose classes all bound before its
        // code runs: the order already lists them, in the file's order.
        let in_order = {
            let mut order = self.class_order.get(start..).unwrap_or_default().iter();
            let mut same = true;
            for k in 0..decls.len() {
                let i = at(k);
                if !fresh.contains(i) {
                    continue;
                }
                match order.next() {
                    Some(n) if *n == decls[i].lc_name => {}
                    _ => {
                        same = false;
                        break;
                    }
                }
            }
            same && order.next().is_none()
        };
        if in_order {
            return;
        }
        let from = start.min(self.class_order.len());
        let bound = self.class_order.split_off(from);
        let mut used = vec![false; bound.len()];
        for k in 0..decls.len() {
            let i = at(k);
            if !fresh.contains(i) {
                continue;
            }
            let d = &decls[i];
            let found = bound
                .iter()
                .enumerate()
                .position(|(j, n)| !used[j] && *n == d.lc_name);
            if let Some(j) = found {
                used[j] = true;
                self.class_order.push(bound[j].clone());
            } else {
                let place = self.class_order.len();
                self.class_order.push(d.lc_name.clone());
                crate::classlink::note_order_placeholder(Rc::as_ptr(d) as usize, place);
            }
        }
        for (j, n) in bound.into_iter().enumerate() {
            if !used[j] {
                self.class_order.push(n);
            }
        }
    }

    /// php-src's C stack at the start of a compilation, for the compiler's
    /// `zend_check_stack_limit()` model: the usable stack
    /// (`zend.max_allowed_stack_size - zend.reserved_stack_size`, whose 0
    /// default reserves `ZEND_ALLOCA_MAX_SIZE + 16 KiB`; with an automatic
    /// maximum, the one the runtime checks use) and the bytes in use (the
    /// native stack used since the first execution, scaled to php-src's
    /// frames as `native_stack_exhausted` does, plus php-src's frames from
    /// `main()` down to the first `zend_compile_expr()`).
    #[cold]
    fn compile_stack_limit(&self) -> Option<compiler::CompileStackLimit> {
        const DEFAULT_RESERVED: usize = 48 << 10;
        const COMPILE_BASE_BYTES: usize = 24 << 10;
        /// `zend_call_stack_init()` when the stack cannot be detected:
        /// `zend_call_stack_default_size()` (8 MiB on Linux) less the
        /// 32 KiB it takes off because the base is not the real one.
        const UNDETECTED_STACK_BYTES: usize = (8 << 20) - (32 << 10);
        let reserved = match usize::try_from(self.ini.get_long("zend.reserved_stack_size")) {
            Ok(0) | Err(_) => DEFAULT_RESERVED,
            Ok(r) => r,
        };
        let stack = match usize::try_from(self.ini.get_long("zend.max_allowed_stack_size")) {
            // -1: unchecked.
            Err(_) => return None,
            // 0: detect; a thread of unknown stack size (declared 0) gets
            // php-src's fallback instead of an empty budget.
            Ok(0) if self.native_stack_size == 0 => UNDETECTED_STACK_BYTES,
            Ok(0) => self.native_stack_size / crate::fiber::STACK_SCALE,
            Ok(m) => m,
        };
        let marker = 0u8;
        let here = std::ptr::addr_of!(marker) as usize;
        let running = self.native_stack_base.saturating_sub(here) / crate::fiber::STACK_SCALE;
        Some(compiler::CompileStackLimit {
            used: COMPILE_BASE_BYTES.saturating_add(running),
            size: stack.saturating_sub(reserved),
        })
    }

    /// Runs the main script; returns normally after shutdown work is done
    /// by the caller.
    pub fn run_main(&mut self, src: &[u8], path: &ZStr) -> Result<(), Throw> {
        self.run_top_level(src, path, false)
    }

    /// Models `zend_call_stack_overflowed()` in `zend_hash_compare` as a
    /// nesting limit for array comparisons: the usable stack
    /// (`zend.max_allowed_stack_size` minus `zend.reserved_stack_size`,
    /// whose 0 default is 48 KiB) over the C stack one nesting level of
    /// `zend_compare` takes.
    #[cold]
    fn apply_compare_depth_limit(&mut self) {
        /// Approximate C stack bytes per nesting level of `zend_compare` /
        /// `zend_hash_compare_impl` / `hash_zval_compare_function`.
        const COMPARE_FRAME_BYTES: usize = 256;
        let max = self.ini.get_long("zend.max_allowed_stack_size");
        let reserved = match usize::try_from(self.ini.get_long("zend.reserved_stack_size")) {
            Ok(0) | Err(_) => 48 << 10,
            Ok(r) => r,
        };
        let limit = match usize::try_from(max) {
            Err(_) => usize::MAX,
            Ok(0) => self.native_stack_size.saturating_sub(reserved) / COMPARE_FRAME_BYTES,
            Ok(m) => m.saturating_sub(reserved) / COMPARE_FRAME_BYTES,
        };
        php_runtime::ops::set_compare_depth_limit(limit.max(1));
    }

    /// Runs top-level eval input, as CLI `-r`, `-B`, `-R`, and `-E` do.
    /// Input has no opening tag and uses Zend's configured internal encoding.
    pub fn run_eval(&mut self, src: &[u8], path: &ZStr) -> Result<(), Throw> {
        self.run_top_level(src, path, true)
    }

    /// The unit the script cache holds for the primary script `path` (its
    /// opened path), when it runs without its source: C's ops were kept with
    /// it. `None`: the caller reads the script and runs it with
    /// [`Vm::run_main`], which does not ask the cache again.
    pub fn cached_main(&mut self, path: &ZStr) -> Option<VmResult<Rc<CompiledUnit>>> {
        SCRIPT_DISCARDED.with(|d| d.set(false));
        let hook = PRECOMPILED_HOOK.with(std::cell::Cell::get)?;
        self.set_script_path(path);
        match hook(self, path) {
            Ok(unit) => unit.filter(|u| u.main.code.zend.is_set()).map(VmResult::Ok),
            Err(t) => Some(Err(t)),
        }
    }

    /// Whether the last [`Vm::cached_main`] dropped the script it asked for
    /// from the cache (`persistent_script->corrupted`).
    pub fn cached_main_discarded(&self) -> bool {
        SCRIPT_DISCARDED.with(std::cell::Cell::get)
    }

    /// [`Vm::run_main`] for a unit from [`Vm::cached_main`].
    pub fn run_cached_main(&mut self, unit: &Rc<CompiledUnit>, path: &ZStr) -> Result<(), Throw> {
        self.begin_top_level(path, false);
        self.run_top_level_unit(unit, &[], path, false)
    }

    /// What an error raised before the primary script could run ends it
    /// with, as [`Vm::run_main`] reports one.
    pub fn end_main(&mut self, t: Throw) -> Result<(), Throw> {
        self.handle_top_throw(t)
    }

    /// The path of the script that runs now.
    fn set_script_path(&mut self, path: &ZStr) {
        if self.script_path != *path {
            let given = std::mem::replace(&mut self.script_path, path.clone());
            // The SAPI's name, given before the request, stays until the
            // request ends; one an earlier run in this request set (`-B`,
            // then `-R`) goes now.
            if self.sapi_script_path.is_empty() {
                self.sapi_script_path = given;
            }
        }
    }

    /// The state a top-level script starts with.
    fn begin_top_level(&mut self, path: &ZStr, is_eval: bool) {
        use std::os::unix::ffi::OsStrExt;
        self.set_script_path(path);
        self.apply_compare_depth_limit();
        if is_eval {
            return;
        }
        // php_execute_script adds the primary script to
        // EG(included_files), by `expand_filepath()`'s name for it:
        // `require_once` of it is a no-op (bug60825).
        let real = match REALPATH_HOOK.with(std::cell::Cell::get) {
            Some(hook) => hook(path.as_bytes()),
            None => std::fs::canonicalize(std::ffi::OsStr::from_bytes(path.as_bytes()))
                .ok()
                .map(|p| p.as_os_str().as_bytes().to_vec()),
        };
        if let Some(real) = real {
            self.included_set.insert(if real == path.as_bytes() {
                path.clone()
            } else {
                ZStr::from(real)
            });
        }
    }

    fn run_top_level(&mut self, src: &[u8], path: &ZStr, is_eval: bool) -> Result<(), Throw> {
        self.begin_top_level(path, is_eval);
        // Share a single `Rc<[u8]>` copy across compilation and `try_zend_main`
        // (eliminating the separate `Vec` + `zend_src` + `Rc::from(Vec)`
        // triple copy). When no `source_filter` hook is installed (or for
        // `eval()`), copy `&[u8]` straight into `Rc<[u8]>`.
        let src: Rc<[u8]> = if is_eval || self.source_filter.is_none() {
            Rc::from(src)
        } else {
            match self.filter_source(path, src.to_vec()) {
                Ok(s) => Rc::from(s),
                Err(t) => return self.handle_top_throw(t),
            }
        };
        // A script runs on C's ops (ALIGNING_DATA.md, step 3), `php -r`
        // code too (`is_eval`: compiled as `eval()`'d code is).
        // The CLI opens its script as a `FILE *` (`cli_seek_file_begin`);
        // the other SAPIs pass a file name, which compiling opens as a
        // stream.
        let compiled = if is_eval || self.sapi_is_cli() {
            self.compile_source(Rc::clone(&src), path, is_eval, !is_eval)
        } else {
            self.compile_read_file(Rc::clone(&src), path)
        };
        let unit = match compiled {
            Ok(CompileOutcome::Ok(u)) => u,
            Ok(CompileOutcome::ParseError(e)) => {
                self.report_uncaught(&e);
                return Err(Throw::Fatal);
            }
            Ok(CompileOutcome::Fatal) => return Err(Throw::Fatal),
            Err(t) => return self.handle_top_throw(t),
        };
        self.run_top_level_unit(&unit, &src, path, is_eval)
    }

    /// Runs the unit of a top-level script. `zend_src` is its source, asked
    /// for when the unit has no ops of C's yet.
    fn run_top_level_unit(
        &mut self,
        unit: &Rc<CompiledUnit>,
        zend_src: &[u8],
        path: &ZStr,
        is_eval: bool,
    ) -> Result<(), Throw> {
        let f = Frame::new(unit.main_code_to_run(), FrameKind::Main);
        self.frames.push(f);
        let base = self.frames.len() - 1;
        if let Err(t) = self.declare_hoisted(unit) {
            self.frames.truncate(base);
            return self.handle_top_throw(t);
        }
        // A main script the ported compiler takes whole runs on C's ops
        // (ALIGNING_DATA.md, step 3), after the old unit declared what it
        // hoists.
        {
            if let Some(r) = self.try_zend_main(zend_src, path, unit, is_eval) {
                self.frames.truncate(base);
                return match r {
                    Ok(v) => {
                        self.main_return = v;
                        Ok(())
                    }
                    Err(t) => self.handle_top_throw(t),
                };
            }
        }
        self.observer_begin_top();
        let r = self.execute(base);
        self.frames.truncate(base);
        match r {
            Ok(v) => {
                self.main_return = v;
                Ok(())
            }
            Err(t) => self.handle_top_throw(t),
        }
    }

    /// Compiles and runs `src` as code an internal function executes
    /// directly (`zend_compile_file()` + `zend_execute()`, as
    /// `Phar::webPhar()` runs the requested entry): global scope, compiled
    /// under `path` like an included file, and a throw propagates to the
    /// calling builtin instead of being reported here. Backtraces skip the
    /// frame and show the builtin's own (`zend_fetch_debug_backtrace`).
    pub fn run_nested_script(&mut self, src: &[u8], path: &ZStr) -> Result<(), Throw> {
        let src: Rc<[u8]> = Rc::from(self.filter_source(path, src.to_vec())?);
        let unit = match self.compile_source(src.clone(), path, false, true)? {
            CompileOutcome::Ok(u) => u,
            CompileOutcome::ParseError(e) => return Err(Throw::Exception(e)),
            CompileOutcome::Fatal => return Err(Throw::Fatal),
        };
        self.declare_hoisted(&unit)?;
        // `zend_execute` of the file's op array, in the global symbol table.
        let cached_oa = unit.main.code.zend.get();
        let fresh_oa = if cached_oa.is_none() {
            self.zend_compile_file(&src, path, &unit, false, None, false)
                .and_then(|c| crate::zend_execute::build_unit_op_array(self, c, path, Some(&unit)))
        } else {
            None
        };
        // In the unit or in `fresh_oa`, both live while it runs.
        let oa: &crate::zend_execute::OpArray = match (cached_oa, fresh_oa.as_deref()) {
            (Some(oa), _) | (None, Some(oa)) => oa,
            (None, None) => {
                let msg = format!(
                    "the code of {} does not run on C's ops yet",
                    path.to_string_lossy()
                );
                return Err(self.fatal(&msg));
            }
        };
        // The calling file's variables are the global table's while the
        // code runs. (The internal function's own old frame is put aside:
        // an include the code makes is the calling file's.)
        let own = self
            .frames
            .last()
            .is_some_and(|f| f.kind() == FrameKind::Builtin)
            .then(|| self.frames.pop_box())
            .flatten();
        let r = crate::zend_execute::run_code(self, oa, true);
        drop(fresh_oa);
        if let Some(f) = own {
            self.frames.push_box(f);
        }
        r.map(|_| ())
    }

    /// `zend_execute` of a script an extension compiled from a string
    /// (`compile_string()`, as `zend_test_compile_string()` does): its
    /// hoisted declarations made, its code run on C's ops in the symbol
    /// table of the code that called (`zend_rebuild_symbol_table`): the
    /// global table from a file's code, a function's own from a function.
    ///
    /// # Errors
    /// What the code throws; a fatal error when the compiler to C's ops
    /// does not take it.
    pub fn zend_execute_unit(
        &mut self,
        src: &[u8],
        path: &ZStr,
        unit: &CompiledUnit,
        parsed: Rc<php_parser::Program>,
    ) -> VmResult<Value> {
        use crate::vm_stack::call_info;
        self.declare_hoisted(unit)?;
        let cached_oa = unit.main.code.zend.get();
        let fresh_oa = if cached_oa.is_none() {
            self.zend_compile_file(src, path, unit, false, Some(parsed), false)
                .and_then(|c| crate::zend_execute::build_unit_op_array(self, c, path, Some(unit)))
        } else {
            None
        };
        // In the unit or in `fresh_oa`, both live while it runs.
        let oa: &crate::zend_execute::OpArray = match (cached_oa, fresh_oa.as_deref()) {
            (Some(oa), _) | (None, Some(oa)) => oa,
            (None, None) => {
                let msg = format!(
                    "the code of {} does not run on C's ops yet",
                    path.to_string_lossy()
                );
                return Err(self.fatal(&msg));
            }
        };
        // The calling user code: `EG(current_execute_data)` out past the
        // internal function that compiled the string.
        let mut ex = self.current_execute_data;
        // SAFETY: the chain of live frames on C's ops; a function's table
        // lives as long as its frame, suspended in the call.
        unsafe {
            while !ex.is_null() && !crate::zend_execute::is_user_code((*ex).func) {
                ex = (*ex).prev_execute_data;
            }
            let in_function = !ex.is_null()
                && (*ex).call_info() & (call_info::CODE | call_info::HAS_SYMBOL_TABLE)
                    != call_info::CODE;
            if in_function {
                // (The function's frame stays attached while the code runs,
                // as in `ZEND_INCLUDE_OR_EVAL`: the code's frame takes over
                // the variables it shares, and the function's frame attached
                // again after, `zend_attach_symbol_table` in
                // `zend_leave_helper`.)
                let t = crate::zend_execute::function_symbol_table(ex);
                let r = crate::zend_execute::run_code_in_table(self, oa, t);
                crate::zend_execute::attach_symbol_table(&mut *t, ex);
                r
            } else {
                // The calling file's variables are the global table's
                // while the code runs. (The internal function's own old
                // frame is put aside: an include the code makes is the
                // calling file's.)
                let own = self
                    .frames
                    .last()
                    .is_some_and(|f| f.kind() == FrameKind::Builtin)
                    .then(|| self.frames.pop_box())
                    .flatten();
                let r = crate::zend_execute::run_code(self, oa, true);
                if let Some(f) = own {
                    self.frames.push_box(f);
                }
                r
            }
        }
    }

    /// The main script compiled to C's ops and run there, if the ported
    /// compiler takes it whole (`None`: it runs on the old ops).
    fn try_zend_main(
        &mut self,
        src: &[u8],
        path: &ZStr,
        unit: &CompiledUnit,
        is_eval: bool,
    ) -> Option<VmResult<Value>> {
        // The op array the script cache keeps with the unit (compiled when
        // the script was cached), as opcache serves its persistent script.
        if let Some(oa) = unit.main.code.zend.get() {
            // (The unit, the caller's, holds the op array while it runs.)
            return Some(crate::zend_execute::run_code(self, oa, false));
        }
        let c = self.zend_compile_file(src, path, unit, false, None, is_eval)?;
        crate::zend_execute::run_main_with(self, c, path, Some(unit))
    }

    /// A file the script cache is about to keep, compiled to C's ops as
    /// opcache compiles one (`ZEND_COMPILE_IGNORE_OTHER_FILES`,
    /// `ZEND_COMPILE_NO_CONSTANT_SUBSTITUTION`, a class statement always
    /// `ZEND_DECLARE_CLASS`, which does nothing for a class bound early):
    /// what it compiles depends on the file alone, so every request that
    /// gets the unit from the cache runs it. Its op arrays are kept with the
    /// unit ([`crate::zend_execute::attach_unit_op_arrays`]). Nothing when
    /// the file does not compile whole, or C's ops are off.
    pub fn compile_zend_ops_for_cache(&mut self, unit: &CompiledUnit, src: &[u8], path: &ZStr) {
        unit.in_script_cache.set(true);
        // The parse the compile of `unit` kept ([`Vm::keep_next_parse_for_cache`]).
        let parsed = self
            .cache_parse
            .take()
            .filter(|(f, _)| f.as_bytes() == path.as_bytes())
            .map(|(_, p)| p);
        if unit.main.code.zend.is_set() {
            return;
        }
        let _persist = crate::zend_opcode::PersistImmutableLiterals::new(true);
        if let Some(c) = self.zend_compile_file(src, path, unit, true, parsed, false) {
            let _ = crate::zend_execute::attach_unit_op_arrays(c, path, unit);
            self.mark_const_args(unit, self.optimization_level());
        }
    }

    /// `zend_accel_compile_pfa` without opcache's script cache
    /// (`zend_compile_ast(ast, ZEND_USER_FUNCTION, declaring_filename)`):
    /// the closure a partial application generates (`crate::pfa`), compiled
    /// from its source as code of the declaring file, the top-level
    /// closure named `name` (`dynamic_func_defs[0]->function_name`), its
    /// body on C's ops. `None` when it does not compile to C's ops. A
    /// compile error in the generated code is the fatal error it reports.
    pub(crate) fn compile_pfa_closure(
        &mut self,
        src: &[u8],
        filename: &ZStr,
        name: &ZStr,
    ) -> VmResult<Option<crate::func::Fun>> {
        let src: Rc<[u8]> = Rc::from(src);
        // (The strings its compile interns stay the request's: the closure
        // is cached for the request only.)
        let _gen = ZStr::begin_literal_generation();
        let _compiling = LiteralCompile;
        let program = match self.parse_source(&src, false, false) {
            Ok(p) => p,
            Err(e) => {
                self.report_compile_error(&e.message, filename, e.line, true);
                return Err(Throw::Fatal);
            }
        };
        let opts = CompileOptions {
            filename: filename.clone(),
            is_eval: false,
            eval_class: None,
            assertions: self.ini.get_long("zend.assertions"),
            eval_parent: None,
            closure_name: Some(name.clone()),
            strict_types: false,
            sprintf_builtin: matches!(
                self.functions.get(b"sprintf".as_slice()),
                Some(crate::func::Func::Builtin(_))
            ),
            array_map_builtin: matches!(
                self.functions.get(b"array_map".as_slice()),
                Some(crate::func::Func::Builtin(_))
            ),
            strlen_builtin: matches!(
                self.functions.get(b"strlen".as_slice()),
                Some(crate::func::Func::Builtin(_))
            ),
            special_builtins: self.special_builtins(),
            no_builtins: self.compile_no_builtins,
            precision: Some(self.precision),
            anon_base: self.anon_counter,
            ct_constants: Some(self.ct_constants()),
            stack_limit: self.compile_stack_limit(),
            user_opcodes: self.user_opcodes(),
            optimization_level: 0,
            body_class_consts: Vec::new(),
        };
        // Single-compile path (issue #61): compile the generated PFA closure
        // directly to C's ops without pre-running the old declarations
        // compiler, then build its `UserFunction` host via `decl_builder`.
        let standalone = {
            let class_table = Rc::new(self.classes.clone());
            let ct_for_const = class_table.clone();
            let classes = crate::zend_compile::ClassLookup(Rc::new(move |lc: &[u8]| {
                match class_table.get(lc).map(|c| &c.decl) {
                    Some(Some(_)) => crate::zend_compile::CLASS_USER + 1,
                    Some(None) => crate::zend_compile::CLASS_INTERNAL,
                    None => crate::zend_compile::CLASS_NONE,
                }
            }));
            // (An internal class's scalar constants.)
            let class_const = crate::zend_compile::ClassConstLookup(Rc::new(
                move |lc: &[u8], cname: &[u8], _pos: u32| {
                    let c = ct_for_const.get(lc)?;
                    if c.decl.is_some() {
                        return None;
                    }
                    known_constant(c, cname)
                },
            ));
            let mut env = crate::zend_compile::ZendCompile::env(
                Some(self.zend_internal_lookup()),
                Some(self.ct_constants()),
                Some(filename.clone()),
                Some(classes),
                None,
                Some(class_const),
            );
            env.anon_base = self.anon_counter;
            env.anon_next = self.anon_counter;
            env.assertions = Some(self.ini.get_long("zend.assertions"));
            env.closure_name_override = Some(name.clone());
            crate::zend_compile::ZendCompile::compile_script_env(&program.statements, env)
        };
        let mut c = match standalone {
            Ok(c) => c,
            Err(crate::zend_compile::CompileFail::Error(e)) => {
                self.report_compile_error(&e.message, filename, e.line, e.is_parse);
                return Err(Throw::Fatal);
            }
            Err(crate::zend_compile::CompileFail::Unsupported) => return Ok(None),
        };
        let rec = c.take_record();
        let anon_end = c.anon_next;
        let built = match crate::decl_builder::build_decls(&program, src.clone(), opts, &rec, None)
        {
            Ok(b) => b,
            Err(e) => {
                self.report_compile_error(&e.message, filename, e.line, e.is_parse);
                return Err(Throw::Fatal);
            }
        };
        self.anon_counter = anon_end;
        let main = crate::decl_builder::build_main_host(
            built.table.clone(),
            filename.clone(),
            false,
            built.main_num_statics,
        );
        let unit = crate::decl_builder::build_unit_from_decls(built, main, anon_end);
        if crate::zend_execute::attach_unit_op_arrays(c, filename, &unit).is_none() {
            // `zend_emit_recorded_errors()` of a compile that failed.
            for (level, msg, line) in &unit.warnings {
                self.error_at(*level, msg, filename, *line)?;
            }
            return Ok(None);
        }
        if self.opcache_dumps() {
            self.opcache_dump(&unit, &src, None, filename);
        }
        // `zend_emit_recorded_errors()`, once the script is cached (and
        // the optimizer has dumped it).
        for (level, msg, line) in &unit.warnings {
            self.error_at(*level, msg, filename, *line)?;
        }
        let f = unit.decls.functions.borrow().first().cloned();
        Ok(f.filter(|f| f.code.zend.is_set()))
    }

    /// Scans top-level statements for `declare(strict_types=...)` (matching
    /// `compiler/stmt.rs::compile_declare`). Returns `Err` on invalid
    /// `strict_types` values or block mode so the caller reports the exact
    /// PHP compile error.
    fn file_strict_types(stmts: &[php_parser::ast::Stmt]) -> compiler::CResult<bool> {
        let mut strict = false;
        for s in stmts {
            match &s.kind {
                php_parser::ast::StmtKind::Declare { directives, body } => {
                    for d in directives {
                        if d.name.eq_ignore_case("strict_types") {
                            match d.value.kind {
                                php_parser::ast::ExprKind::Int(v) if v == 0 || v == 1 => {
                                    if body.is_some() {
                                        return Err(compiler::CompileError {
                                            message:
                                                "strict_types declaration must not use block mode"
                                                    .into(),
                                            line: d.span.line,
                                            is_parse: false,
                                            warnings: Vec::new(),
                                        });
                                    }
                                    strict = v == 1;
                                }
                                _ => {
                                    return Err(compiler::CompileError {
                                        message:
                                            "strict_types declaration must have 0 or 1 as its value"
                                                .into(),
                                        line: d.span.line,
                                        is_parse: false,
                                        warnings: Vec::new(),
                                    });
                                }
                            }
                        }
                    }
                    if let Some(b) = body {
                        // Nested `strict_types` inside block-mode declare is rejected
                        // by php-parser already; check defensively.
                        if Self::file_strict_types(std::slice::from_ref(b))? {
                            strict = true;
                        }
                    }
                }
                php_parser::ast::StmtKind::Namespace { body: Some(b), .. } => {
                    if Self::file_strict_types(b)? {
                        strict = true;
                    }
                }
                _ => {}
            }
        }
        Ok(strict)
    }

    /// Single-compile path (issue #61 stage 5): compiles a parsed file directly
    /// to C's ops without running the old declarations compiler, builds the
    /// `CompiledUnit` from its `DeclRecorder` + AST via `decl_builder`, and
    /// attaches every op array (main, functions, closures, methods, property
    /// hooks) onto the unit's hosts.
    ///
    /// Returns `None` when C's ops refuse any part of the file (the caller
    /// falls back to the legacy `compile_with_functions` path); `Some(Err(e))`
    /// for a real PHP compile error; `Some(Ok(unit))` when the unit is ready
    /// to hoist and run without a second compile pass.
    #[allow(clippy::too_many_lines, clippy::type_complexity)]
    fn compile_source_standalone(
        &mut self,
        program: &php_parser::Program,
        src: &Rc<[u8]>,
        path: &ZStr,
        opts: &CompileOptions,
        for_cache: bool,
        other_files: OtherFiles,
    ) -> Option<compiler::CResult<CompiledUnit>> {
        // SAFETY: `compile_source_standalone` only reads `self.classes` and
        // drops `env` (holding these lookup closures) before returning.
        let classes_ptr: *const crate::class::NameMap<Rc<crate::class::Class>> =
            std::ptr::from_ref(&*self.classes);
        // Other files' functions and classes ([`OtherFiles`]): those of code
        // run before an `eval()`, and other files' unless opcache compiles
        // this one.
        let seen = !matches!(other_files, OtherFiles::Hidden);
        let (record, told) = match other_files {
            OtherFiles::Recorded(r) => (Some(r), None),
            OtherFiles::Told(t) => (None, Some(t)),
            OtherFiles::Hidden | OtherFiles::Seen => (None, None),
        };
        // A class looked up: the table's entry, recorded.
        let find_class = {
            let record = record.clone();
            move |lc: &[u8]| {
                // SAFETY: `self.classes` is unchanged for the lifetime of `env`.
                let found = unsafe { &*classes_ptr }.get(lc);
                note_lookup(
                    record.as_ref(),
                    reuse::Lookup::Class(lc.into(), reuse::class_identity(found)),
                );
                found
            }
        };
        let classes = if seen {
            let find_class = find_class.clone();
            let told = told.clone();
            crate::zend_compile::ClassLookup(Rc::new(move |lc: &[u8]| {
                let kind = class_kind(find_class(lc));
                evals::note(told.as_ref(), || evals::Fact::class(lc, kind));
                kind
            }))
        } else {
            let internal = self
                .ini
                .get("opcache.file_cache")
                .is_none_or(<[u8]>::is_empty)
                .then(|| self.internal_class_names());
            crate::zend_compile::ClassLookup(Rc::new(move |lc: &[u8]| {
                if internal.as_ref().is_some_and(|i| i.contains(lc)) {
                    crate::zend_compile::CLASS_INTERNAL
                } else {
                    crate::zend_compile::CLASS_NONE
                }
            }))
        };
        // (What each lookup below answered is kept with the unit.)
        let ct_asked: Rc<std::cell::RefCell<Vec<crate::compiler::ct_eval::CtAsked>>> =
            Rc::default();
        // `CG(class_table)` for the bodies' fetches of another class's
        // constant (`zend_try_ct_eval_class_const`; the file's own classes
        // are added in `compile_standalone_core`): not while opcache
        // compiles the file (`ZEND_COMPILE_NO_CONSTANT_SUBSTITUTION`).
        let class_const = seen.then(|| {
            let find_class = find_class.clone();
            let told = told.clone();
            let asked = ct_asked.clone();
            crate::zend_compile::ClassConstLookup(Rc::new(
                move |lc: &[u8], name: &[u8], _pos: u32| {
                    let class = find_class(lc);
                    let v = class.and_then(|c| ct_class_constant(c, name));
                    // (An internal class's answer is the same in every
                    // request.)
                    if class.is_none_or(|c| c.decl.is_some()) {
                        let was = v.as_ref().map(crate::compiler::ct_eval::detached);
                        crate::compiler::ct_eval::CtAsked::ClassConstant(
                            lc.into(),
                            name.into(),
                            was,
                        )
                        .note(&asked);
                    }
                    evals::note(told.as_ref(), || {
                        evals::Fact::decl_constant(lc, name, v.as_ref())
                    });
                    v
                },
            ))
        });

        // `CG(class_table)` for the declarations' constant expressions
        // (`zend_try_ct_eval_class_const`, and the classes the file binds
        // early): not while opcache compiles the file
        // (`ZEND_COMPILE_NO_CONSTANT_SUBSTITUTION`,
        // `ZEND_COMPILE_DELAYED_BINDING`).
        // The user constants defined before the file, which a compile
        // without opcache's `ZEND_COMPILE_NO_CONSTANT_SUBSTITUTION`
        // substitutes (`can_ct_eval_const`).
        let ct_constants = opts.ct_constants.as_ref().map(|table| {
            if !seen {
                return table.clone();
            }
            let asked = ct_asked.clone();
            // SAFETY: as `classes_ptr`: the VM is not changed while `env`
            // (holding this closure) lives; it is only read.
            let vm_ptr: *const Vm = std::ptr::from_ref(&*self);
            table.with_user(crate::compiler::CtUserConstants(Rc::new(
                move |name: &[u8]| {
                    // SAFETY: see `vm_ptr`.
                    let v = unsafe { &*vm_ptr }.ct_user_constant(name);
                    let was = v.as_ref().map(crate::compiler::ct_eval::detached);
                    crate::compiler::ct_eval::CtAsked::Constant(name.into(), was).note(&asked);
                    v
                },
            )))
        });
        let ct_class_table = seen.then(|| {
            use crate::compiler::ct_eval::CtAsked;
            let (find_const, find_has) = (find_class.clone(), find_class.clone());
            let (told_const, told_has) = (told.clone(), told.clone());
            let (asked_const, asked_has, asked_binds) =
                (ct_asked.clone(), ct_asked.clone(), ct_asked.clone());
            // SAFETY: as `classes_ptr`: the VM is not changed while `env`
            // (holding this closure) lives; it is only read.
            let vm_ptr: *const Vm = std::ptr::from_ref(&*self);
            crate::compiler::ct_eval::CtClassTable {
                constant: Rc::new(move |lc: &[u8], name: &[u8]| {
                    let v = find_const(lc).and_then(|c| ct_class_constant(c, name));
                    let was = v.as_ref().map(crate::compiler::ct_eval::detached);
                    CtAsked::ClassConstant(lc.into(), name.into(), was).note(&asked_const);
                    evals::note(told_const.as_ref(), || {
                        evals::Fact::decl_constant(lc, name, v.as_ref())
                    });
                    v
                }),
                has_class: Rc::new(move |lc: &[u8]| {
                    let kind = class_kind(find_has(lc));
                    evals::note(told_has.as_ref(), || evals::Fact::class(lc, kind));
                    let found = kind != crate::zend_compile::CLASS_NONE;
                    CtAsked::Class(lc.into(), found).note(&asked_has);
                    found
                }),
                early_binds: Rc::new(move |decl: &crate::class::ClassDecl, index: usize| {
                    // SAFETY: see `vm_ptr`.
                    let binds = unsafe { &*vm_ptr }.can_early_bind(decl);
                    CtAsked::EarlyBinds(index, binds).note(&asked_binds);
                    binds
                }),
            }
        });

        // The methods of the classes declared before the file
        // (`zend_compile_static_call`): an internal class's unless a file
        // cache may keep the script (`ZEND_COMPILE_IGNORE_INTERNAL_CLASSES`),
        // another file's only where those are seen
        // (`ZEND_COMPILE_IGNORE_OTHER_FILES`).
        let internal_methods = seen
            || self
                .ini
                .get("opcache.file_cache")
                .is_none_or(<[u8]>::is_empty);
        let told_methods = told.clone();
        let others = crate::zend_compile::OtherClassMethods(Rc::new(move |c: &[u8], m: &[u8]| {
            let bound = find_class(c).and_then(|cls| {
                let allowed = if cls.decl.is_none() {
                    internal_methods
                } else {
                    seen
                };
                allowed.then(|| bound_method(cls, m))?
            });
            evals::note(told_methods.as_ref(), || {
                evals::Fact::method(c, m, bound.as_ref())
            });
            bound
        }));
        // The internal classes' constants for the optimizer
        // (`zend_optimizer_get_class_entry`): of a script opcache compiles,
        // unless a file cache may keep it.
        let internal_const = (for_cache && !seen && internal_methods).then(|| {
            Rc::new(move |lc: &[u8], name: &[u8]| {
                // SAFETY: as `find_class`.
                let c = unsafe { &*classes_ptr }.get(lc)?;
                c.decl.is_none().then(|| ct_class_constant(c, name))?
            }) as crate::zend_opt::class_consts::InternalConst
        });
        let internal = Some(self.zend_internal_lookup());
        let functions_ptr: *const crate::class::NameMap<crate::func::Func> =
            std::ptr::from_ref(&self.functions);
        let user_fns = seen.then(|| {
            crate::zend_compile::UserLookup(Rc::new(move |lc: &[u8]| {
                // SAFETY: `self.functions` is unchanged for the lifetime of `env`.
                let found = unsafe { &*functions_ptr }.get(lc);
                note_lookup(
                    record.as_ref(),
                    reuse::Lookup::Function(lc.into(), reuse::identity(found)),
                );
                let known = found.and_then(known_user);
                evals::note(told.as_ref(), || evals::Fact::function(lc, known.as_ref()));
                known
            }))
        });
        compile_standalone_core(
            program,
            src,
            path,
            opts,
            for_cache,
            self.optimization_level(),
            self.anon_counter,
            self.ini.get_long("zend.assertions"),
            internal,
            user_fns,
            ct_constants,
            Some(classes),
            class_const,
            Some(others),
            ct_class_table,
            internal_const,
        )
        .map(|r| {
            r.map(|mut u| {
                if for_cache {
                    self.mark_const_args(&u, self.optimization_level());
                }
                u.ct_asked = ct_asked.take();
                u
            })
        })
    }

    /// Whether the class table still gives what compiling `unit` found
    /// there ([`crate::compiler::ct_eval::CtAsked`]): a cache serving the
    /// unit again asks first.
    pub(crate) fn ct_asked_holds(&self, unit: &CompiledUnit) -> bool {
        use crate::compiler::ct_eval::CtAsked;
        unit.ct_asked.iter().all(|a| match a {
            CtAsked::Class(lc, was) => self.classes.get(&**lc).is_some() == *was,
            CtAsked::ClassConstant(lc, name, was) => {
                let now = self
                    .classes
                    .get(&**lc)
                    .and_then(|c| ct_class_constant(c, name));
                match (now, was) {
                    (None, None) => true,
                    (Some(now), Some(was)) => {
                        php_runtime::ops::is_identical(&now, was).unwrap_or(false)
                    }
                    _ => false,
                }
            }
            CtAsked::EarlyBinds(index, was) => unit
                .decls
                .classes
                .borrow()
                .get(*index)
                .is_some_and(|decl| self.can_early_bind(decl) == *was),
            CtAsked::Constant(name, was) => match (self.ct_user_constant(name), was) {
                (None, None) => true,
                (Some(now), Some(was)) => {
                    php_runtime::ops::is_identical(&now, was).unwrap_or(false)
                }
                _ => false,
            },
        })
    }

    /// The value of user constant `name` (its table key) where the compiler
    /// may substitute it (`can_ct_eval_const` without
    /// `ZEND_COMPILE_NO_CONSTANT_SUBSTITUTION`): one not deprecated
    /// (`#[\Deprecated]`), with a scalar value or an array of scalars
    /// ([`crate::compiler::ct_eval::substitutable`]).
    pub(crate) fn ct_user_constant(&self, name: &[u8]) -> Option<Value> {
        // (Every user constant has its file: `declare_constant`.)
        if !self.const_files.contains_key(name) {
            return None;
        }
        let v = self.constants.get(name)?;
        let deprecated = self.const_attributes.get(name).is_some_and(|attrs| {
            attrs
                .iter()
                .any(|a| a.name.eq_ignore_ascii_case(b"Deprecated"))
        });
        if deprecated
            || self.deprecated_constants.contains_key(name)
            || !crate::compiler::ct_eval::substitutable(v)
        {
            return None;
        }
        crate::compiler::ct_eval::keep_past_request(v);
        Some(v.clone())
    }
}

/// Whether `zend_compile_class_decl()` binds the named class `decl` as it
/// compiles it, so that it takes no runtime definition key: a top-level
/// class without interfaces (an enum's, `Stringable` for a `__toString()`
/// outside a trait), traits or a property hook whose variance waits on an
/// undeclared class, whose parent is in `CG(class_table)` (`classes`, or
/// bound earlier in the file: `bound_here`), or which has none and whose
/// name is free there. A class bound joins `bound_here`.
///
/// `zend_try_early_bind()` also gives up when a method's or property's
/// variance check against the parent waits on an undeclared class; that
/// check needs the built declarations, which come after the names, and
/// is left out here (`Vm::declare_hoisted` makes it).
fn binds_early(
    decl: &php_parser::ast::ClassDecl,
    ns: &crate::zend_compile::NsCtx,
    top_level: bool,
    classes: Option<&crate::zend_compile::ClassLookup>,
    bound_here: &mut Vec<Vec<u8>>,
) -> bool {
    use php_parser::ast::{ClassKind, ClassMemberKind};
    if !top_level || decl.kind == ClassKind::Enum || !decl.implements.is_empty() {
        return false;
    }
    let Some(name) = decl.name.as_ref() else {
        return false;
    };
    // (Lower-cased in place: a name may be long, and `bug43128.phpt`'s
    // 10 MB one is counted in copies.)
    let lc = lower(ns.prefix_with_ns(&name.name));
    let known = |n: &[u8], bound_here: &[Vec<u8>]| {
        bound_here.iter().any(|b| b.as_slice() == n)
            || classes.is_some_and(|c| (c.0)(n) != crate::zend_compile::CLASS_NONE)
    };
    for m in &decl.members {
        match &m.kind {
            ClassMemberKind::TraitUse(_) => return false,
            ClassMemberKind::Method(md)
                if decl.kind != ClassKind::Trait
                    && md.name.name.eq_ignore_ascii_case(b"__tostring") =>
            {
                return false;
            }
            ClassMemberKind::Property(g) => {
                // `num_hooked_prop_variance_checks`: a `set` hook whose
                // check of the property's type against its parameter's
                // waits on a class not declared yet
                // (`zend_verify_property_hook_variance`, as
                // `Vm::hook_variance_unresolved`): a class of the
                // property's type the parameter's names too needs none;
                // another must be declared, and so must the parameter's
                // classes. An untyped parameter has the property's type.
                let resolved = |t: Option<&php_parser::ast::Type>| {
                    let mut names = Vec::new();
                    if let Some(t) = t {
                        type_class_names(t, &mut names);
                    }
                    names
                        .into_iter()
                        .map(|n| lower(ns.resolve_class_name(n)))
                        .collect::<Vec<_>>()
                };
                let prop = resolved(g.ty.as_ref());
                for h in g.props.iter().flat_map(|p| p.hooks.iter().flatten()) {
                    if !h.name.name.eq_ignore_ascii_case(b"set") {
                        continue;
                    }
                    let Some(ty) = h.params.iter().flatten().next().and_then(|p| p.ty.as_ref())
                    else {
                        continue;
                    };
                    let param = resolved(Some(ty));
                    let declared = |n: &Vec<u8>| *n == lc || known(n, bound_here);
                    let mut others = prop.iter().filter(|n| !param.contains(n)).peekable();
                    if others.peek().is_some()
                        && (!others.all(declared) || !param.iter().all(declared))
                    {
                        return false;
                    }
                }
            }
            _ => {}
        }
    }
    let bound = match &decl.extends {
        Some(p) => known(&lower(ns.resolve_class_name(p)), bound_here),
        None => !known(&lc, bound_here),
    };
    if bound {
        bound_here.push(lc);
    }
    bound
}

/// `name` in lower case, in place.
fn lower(mut name: Vec<u8>) -> Vec<u8> {
    name.make_ascii_lowercase();
    name
}

/// The class names the declared type `t` names, as written: what its
/// variance checks may have to load (`self`, `parent` and the builtin
/// types left out).
fn type_class_names<'a>(t: &'a php_parser::ast::Type, out: &mut Vec<&'a php_parser::ast::Name>) {
    use php_parser::ast::TypeKind;
    match &t.kind {
        TypeKind::Named(n) => {
            let lc = n.name.to_ascii_lowercase();
            let builtin = matches!(
                lc.as_slice(),
                b"int"
                    | b"float"
                    | b"string"
                    | b"bool"
                    | b"false"
                    | b"true"
                    | b"null"
                    | b"void"
                    | b"never"
                    | b"mixed"
                    | b"object"
                    | b"iterable"
                    | b"self"
                    | b"parent"
            );
            if !builtin {
                out.push(n);
            }
        }
        TypeKind::Nullable(inner) => type_class_names(inner, out),
        TypeKind::Union(ts) | TypeKind::Intersection(ts) => {
            for t in ts {
                type_class_names(t, out);
            }
        }
        TypeKind::Array | TypeKind::Callable | TypeKind::Static => {}
    }
}

/// Core standalone single-compile C-ops + `decl_builder` pipeline, shared by
/// `Vm::compile_source_standalone` and `compiler::compile_with_functions`.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(crate) fn compile_standalone_core(
    program: &php_parser::Program,
    src: &Rc<[u8]>,
    path: &ZStr,
    opts: &CompileOptions,
    for_cache: bool,
    opt_level: u32,
    anon_base: u32,
    assertions: i64,
    internal: Option<crate::zend_compile::InternalLookup>,
    user_fns: Option<crate::zend_compile::UserLookup>,
    ct_constants: Option<crate::compiler::CtConstants>,
    classes: Option<crate::zend_compile::ClassLookup>,
    class_const: Option<crate::zend_compile::ClassConstLookup>,
    others: Option<crate::zend_compile::OtherClassMethods>,
    ct_class_table: Option<crate::compiler::ct_eval::CtClassTable>,
    internal_const: Option<crate::zend_opt::class_consts::InternalConst>,
) -> Option<compiler::CResult<CompiledUnit>> {
    let attach_parse_warnings = |mut e: compiler::CompileError| -> compiler::CompileError {
        if !program.warnings.is_empty() {
            let mut pw: Vec<(i64, String, u32)> = program
                .warnings
                .iter()
                .map(|w| {
                    let level = match w.level {
                        php_parser::ast::DiagnosticLevel::CompileWarning => 128,
                        php_parser::ast::DiagnosticLevel::Deprecated => 8192,
                        php_parser::ast::DiagnosticLevel::Warning => 2,
                    };
                    (level, w.message.clone(), w.line)
                })
                .collect();
            pw.extend(e.warnings);
            e.warnings = pw;
        }
        e
    };
    let strict_types = match Vm::file_strict_types(&program.statements) {
        Ok(v) => v || opts.strict_types,
        Err(e) => return Some(Err(attach_parse_warnings(e))),
    };
    let _dce = crate::zend_compile::DceStatics::new(
        for_cache && opt_level & (1 << 5) != 0 && opt_level & (1 << 13) != 0,
    );
    let _call_graph = crate::zend_compile::CallGraphPass::new(
        for_cache && opt_level & (1 << 5) != 0 && opt_level & (1 << 6) != 0,
    );
    let _zopt = crate::zend_opt::ZendOptLevel::new(if for_cache && opts.optimization_level == 0 {
        opt_level
    } else {
        0
    });
    // (A guard the caller holds keeps it on: a cache test compiles as the
    // script cache does, through `compiler::compile`, which is not one.)
    let _persist = crate::zend_opcode::PersistImmutableLiterals::new(
        for_cache || crate::zend_opcode::persist_immutable_literals_active(),
    );

    // Single borrowing AST pre-scan: collects top-level functions, named
    // classes, inner classes, and anonymous classes with zero AST clones.
    let scanned = crate::zend_compile::scan_file_decls(&program.statements);

    // `CG(rtd_key_counter)`, numbered before the passes so that the method
    // pass (`menv.class_name`, `__CLASS__`, `__METHOD__`, closure names)
    // and the main/body passes (`DECLARE_ANON_CLASS`) share the names: an
    // anonymous class takes the next number for its name as its
    // declaration starts, a named class that is not bound early takes one
    // for its runtime definition key as its declaration ends, in the order
    // `zend_compile` meets them.
    let mut anon_counter = anon_base;
    let mut anon_table: Vec<(u32, Vec<u8>, Option<Vec<u8>>)> =
        Vec::with_capacity(scanned.anon_classes.len());
    // The file's classes bound early so far, in `CG(class_table)` for the
    // classes after them (dropped with the loop: their names may be long).
    let mut bound_here: Vec<Vec<u8>> = Vec::new();
    for key in &scanned.rtd_keys {
        match key {
            crate::zend_compile::RtdKey::Anon(cd, ns) => {
                let (name, parent) = match crate::zend_compile::mint_anon_class_name(
                    cd,
                    ns,
                    path.as_bytes(),
                    anon_counter,
                ) {
                    Ok(v) => v,
                    Err(crate::zend_compile::CompileFail::Error(e)) => {
                        return Some(Err(attach_parse_warnings(e)))
                    }
                    Err(crate::zend_compile::CompileFail::Unsupported) => return None,
                };
                anon_counter = anon_counter.wrapping_add(1);
                anon_table.push((cd.span.start, name, parent));
            }
            crate::zend_compile::RtdKey::Named {
                decl,
                ns,
                top_level,
            } => {
                if !binds_early(decl, ns, *top_level, classes.as_ref(), &mut bound_here) {
                    anon_counter = anon_counter.wrapping_add(1);
                }
            }
        }
    }
    drop(bound_here);
    let anon_lookup = if anon_table.is_empty() {
        None
    } else {
        let table = anon_table.clone();
        Some(crate::zend_compile::AnonClassLookup(Rc::new(
            move |start: u32| {
                table
                    .iter()
                    .find(|(s, _, _)| *s == start)
                    .map(|(_, n, p)| (n.clone(), p.clone()))
            },
        )))
    };

    let class_table = classes.clone();
    let decl_ct_constants = ct_constants.clone();
    // The file's top-level classes, each with whether its declaration binds
    // it at compile time (`zend_compile_class_decl`), shared by the two
    // lookups below (a name is not copied again: `Zend/tests/bug43128.phpt`).
    let bound_classes: Rc<[crate::zend_compile::CtClass]> = crate::zend_compile::ct_bound_classes(
        scanned
            .file_classes
            .iter()
            .filter(|c| c.4)
            .map(|(d, ns, ..)| (*d, ns)),
        class_table.as_ref(),
    )
    .into();
    // Their constants, as each class's members compile below: a fetch
    // compiled after a class is bound substitutes them, where another
    // class's may be substituted at all (`class_const`).
    let file_consts = crate::zend_compile::FileClassConsts::default();
    // And as the optimizer sees them, which runs on each op array as it is
    // built (pass 1; a script for the cache only: the level is 0 otherwise).
    let fold_consts =
        (crate::zend_opt::current_level() & compiler::optimizer::PASS_1 != 0).then(|| {
            Rc::new(crate::zend_opt::class_consts::FileConsts::new(
                scanned
                    .file_classes
                    .iter()
                    .map(|(d, ns, ..)| (*d, ns))
                    .chain(scanned.inner_classes.iter().map(|(d, ns, _)| (*d, ns)))
                    .chain(scanned.anon_classes.iter().map(|(d, ns)| (*d, ns))),
                &bound_classes,
                internal_const,
            ))
        });
    let _fold = crate::zend_opt::class_consts::ActiveConsts::new(fold_consts.clone());
    let class_const = class_const.map(|table| {
        crate::zend_compile::file_class_const_lookup(
            bound_classes.clone(),
            file_consts.clone(),
            Some(table),
        )
    });
    // The values the bodies substitute for the constants of the class being
    // compiled, by the class's first source byte, which its declaration's
    // constants then take (`decl_builder`): a literal is one more holder of
    // the constant's own array, as in C.
    let mut body_class_consts: Vec<(u32, Vec<u8>, Value)> = Vec::new();
    let mut env = crate::zend_compile::ZendCompile::env(
        internal,
        ct_constants,
        Some(path.clone()),
        classes,
        None,
        class_const,
    );
    env.user_fns = user_fns;
    env.anon_base = anon_base;
    env.anon_next = anon_counter;
    env.anon_class = anon_lookup;
    env.stack_limit = opts.stack_limit;
    env.no_builtins = opts.no_builtins;
    env.precision = opts.precision;
    env.strict_types = strict_types;
    env.is_eval = opts.is_eval;
    env.class_name = opts.eval_class.clone();
    env.closure_name_override = opts.closure_name.clone();
    env.halt_offset = program
        .halt_compiler_offset
        .and_then(|o| i64::try_from(o).ok());
    env.assertions = Some(assertions);

    // Compiled method & hook op arrays awaiting attachment once
    // `decl_builder` constructs the unit's `ClassDecl`s.
    // Keyed by `(class_join_start: Option<u32>, class_name_bytes, class_line, member_name, is_hook, oa, nested)`.
    let mut pending_methods: Vec<(
        Option<u32>,
        Vec<u8>,
        u32,
        Vec<u8>,
        bool,
        Box<crate::zend_execute::OpArray>,
        Vec<(ZStr, Box<crate::zend_execute::OpArray>)>,
    )> = Vec::new();
    // Deferred method/hook compile errors: only surfaced after
    // `compile_script_env` if the declaring class survived into `rec.classes`
    // (dead-code-eliminated classes such as `assert(false && new class { ... })`
    // are never compiled by php-src).
    let mut pending_method_errors: Vec<(Option<u32>, Vec<u8>, u32, compiler::CompileError)> =
        Vec::new();
    // The static calls a method body, a function or the main script makes
    // to a class named by a literal, bound where C's compile finds the class
    // (`zend_compile_static_call`): the methods see it too.
    env.method_on_zend = Some(crate::zend_compile::static_method_lookup(
        bound_classes,
        others,
    ));

    {
        let mut fenv = env.method_env();
        fenv.declared = std::rc::Rc::new(scanned.functions);
        let mut work: Vec<(
            &php_parser::ast::ClassDecl,
            crate::zend_compile::NsCtx,
            u32,
            Option<u32>,
        )> = Vec::with_capacity(
            scanned.file_classes.len() + scanned.inner_classes.len() + scanned.anon_classes.len(),
        );
        for (d, ns, line, start, _) in scanned.file_classes {
            work.push((d, ns, line, Some(start)));
        }
        for (d, ns, line) in scanned.inner_classes {
            work.push((d, ns, line, None));
        }
        for (d, ns) in scanned.anon_classes {
            let line = d.span.line;
            let start = d.span.start;
            work.push((d, ns, line, Some(start)));
        }

        for (d, ns, line, join_start) in work {
            if d.members.is_empty() && d.extends.is_none() {
                continue;
            }
            if let Some(f) = &fold_consts {
                f.enter(Some(d.span.start));
            }
            let is_trait = d.kind == php_parser::ast::ClassKind::Trait;
            let full = if d.name.is_none() {
                let start = d.span.start;
                let (_, n, _) = anon_table.iter().find(|(s, _, _)| *s == start)?;
                n.clone()
            } else {
                let Some(name) = d.name.as_ref() else {
                    continue;
                };
                ns.prefix_with_ns(&name.name)
            };
            let lc = full.to_ascii_lowercase();

            let mut menv = fenv.method_env();
            menv.ns = ns;
            menv.class_name = Some(ZStr::from(full.clone()));
            menv.in_trait = is_trait;
            menv.ticks = crate::zend_compile::file_ticks_at(&program.statements, d.span.start);
            let class_methods = crate::zend_compile::ClassMethods::default();
            menv.class_methods = class_methods.clone();
            let class_consts = crate::zend_compile::ClassConsts::default();
            menv.class_consts = class_consts.clone();

            let mut hooked: Vec<(
                &[u8],
                Option<&php_parser::ast::Type>,
                &[php_parser::ast::PropertyHook],
            )> = Vec::new();
            for m in &d.members {
                match &m.kind {
                    php_parser::ast::ClassMemberKind::Const(_) if is_trait => continue,
                    php_parser::ast::ClassMemberKind::Const(g) => {
                        let deprecated = menv.has_deprecated_attribute(&g.attributes);
                        // (`zend_verify_ct_const_access` from another class:
                        // public only.)
                        let public = !g.modifiers.intersects(
                            php_parser::ast::Modifiers::PRIVATE
                                | php_parser::ast::Modifiers::PROTECTED,
                        );
                        for c in &g.consts {
                            let value = menv.class_const_value(&c.value, g.ty.as_ref());
                            if let Some(f) = &fold_consts {
                                f.declare(&c.name.name, value.as_ref().filter(|_| !deprecated));
                            }
                            if let Some(v) = &value {
                                body_class_consts.push((
                                    d.span.start,
                                    c.name.name.to_vec(),
                                    v.clone(),
                                ));
                            }
                            file_consts
                                .borrow_mut()
                                .entry(d.span.end)
                                .or_default()
                                .push((
                                    c.name.name.to_vec(),
                                    value.clone().filter(|_| public && !deprecated),
                                ));
                            class_consts
                                .borrow_mut()
                                .push(crate::zend_compile::ClassConstCt {
                                    name: c.name.name.to_vec(),
                                    value,
                                    deprecated,
                                });
                        }
                        continue;
                    }
                    php_parser::ast::ClassMemberKind::EnumCase(ec) => {
                        file_consts
                            .borrow_mut()
                            .entry(d.span.end)
                            .or_default()
                            .push((ec.name.name.to_vec(), None));
                        class_consts
                            .borrow_mut()
                            .push(crate::zend_compile::ClassConstCt {
                                name: ec.name.name.to_vec(),
                                value: None,
                                deprecated: false,
                            });
                        continue;
                    }
                    php_parser::ast::ClassMemberKind::Property(pg) => {
                        for p in &pg.props {
                            if let Some(h) = &p.hooks {
                                hooked.push((&p.name.name[..], pg.ty.as_ref(), h));
                            }
                        }
                        continue;
                    }
                    _ => {}
                }
                let php_parser::ast::ClassMemberKind::Method(md) = &m.kind else {
                    continue;
                };
                for p in &md.params {
                    if let Some(h) = &p.hooks {
                        hooked.push((&p.name.name[..], p.ty.as_ref(), h));
                    }
                }
                let call_notice = menv.has_call_attribute(&md.attributes);
                class_methods
                    .borrow_mut()
                    .push(crate::zend_compile::ClassMethod {
                        lc: md.name.name.to_ascii_lowercase(),
                        bound: md.modifiers.intersects(
                            php_parser::ast::Modifiers::PRIVATE | php_parser::ast::Modifiers::FINAL,
                        ),
                        ref_params: (
                            md.params.iter().map(|p| p.by_ref).collect(),
                            md.params.last().is_some_and(|p| p.variadic),
                        ),
                        names: crate::zend_compile::param_names(&md.params),
                        on_zend: !call_notice,
                    });
                if md.body.is_none() {
                    if let Some(e) = class_methods.borrow_mut().last_mut() {
                        e.on_zend = false;
                    }
                    continue;
                }
                let (fn_base, cls_base) = fenv.record_counts();
                menv.fn_idx_base = fn_base;
                menv.class_idx_base = cls_base;
                crate::zend_compile::reset_unsupported();
                let mut mc = match menv.compile_method(&lc, md) {
                    Ok(mc) => mc,
                    Err(crate::zend_compile::CompileFail::Error(e)) => {
                        pending_method_errors.push((join_start, full.clone(), line, e));
                        continue;
                    }
                    Err(crate::zend_compile::CompileFail::Unsupported) => return None,
                };
                fenv.merge_record(mc.take_record());
                menv.anon_next = mc.anon_next;
                let mut nested = Vec::new();
                let oa = crate::zend_execute::build_op_array(mc, path, &mut nested)?;
                pending_methods.push((
                    join_start,
                    full.clone(),
                    line,
                    md.name.name.to_vec(),
                    false,
                    oa,
                    nested,
                ));
            }
            for (pname, ty, hooks) in hooked {
                for h in hooks {
                    let Some(md) = crate::zend_compile::hook_as_method(pname, ty, h) else {
                        continue;
                    };
                    let (fn_base, cls_base) = fenv.record_counts();
                    menv.fn_idx_base = fn_base;
                    menv.class_idx_base = cls_base;
                    crate::zend_compile::reset_unsupported();
                    let mut mc = match menv.compile_method(&lc, &md) {
                        Ok(mc) => mc,
                        Err(crate::zend_compile::CompileFail::Error(e)) => {
                            pending_method_errors.push((join_start, full.clone(), line, e));
                            continue;
                        }
                        Err(crate::zend_compile::CompileFail::Unsupported) => return None,
                    };
                    fenv.merge_record(mc.take_record());
                    menv.anon_next = mc.anon_next;
                    let mut nested = Vec::new();
                    let oa = crate::zend_execute::build_op_array(mc, path, &mut nested)?;
                    pending_methods.push((
                        join_start,
                        full.clone(),
                        line,
                        md.name.name.to_vec(),
                        true,
                        oa,
                        nested,
                    ));
                }
            }
            fenv.anon_next = menv.anon_next;
        }
        if let Some(f) = &fold_consts {
            f.enter(None);
        }
        env.merge_record(fenv.take_record());
        env.anon_next = fenv.anon_next;
    }

    crate::zend_compile::reset_unsupported();
    let mut c = match crate::zend_compile::ZendCompile::compile_script_env(&program.statements, env)
    {
        Ok(c) => c,
        Err(crate::zend_compile::CompileFail::Error(e)) => {
            return Some(Err(attach_parse_warnings(e)))
        }
        Err(crate::zend_compile::CompileFail::Unsupported) => return None,
    };
    let rec = c.take_record();
    for (join_start, cls_name, cls_line, e) in pending_method_errors {
        let live = if let Some(start) = join_start {
            rec.classes.iter().any(|r| r.start == start)
        } else {
            rec.classes
                .iter()
                .any(|r| r.name.eq_ignore_ascii_case(&cls_name) && r.line == cls_line)
        };
        if live {
            return Some(Err(attach_parse_warnings(e)));
        }
    }
    let anon_end = anon_counter.max(c.anon_next);

    let mut replay_opts = opts.clone();
    replay_opts.strict_types = strict_types;
    // (The declarations substitute what the bodies do.)
    replay_opts.ct_constants = decl_ct_constants;
    replay_opts.body_class_consts = body_class_consts;
    let built = match crate::decl_builder::build_decls(
        program,
        src.clone(),
        replay_opts,
        &rec,
        ct_class_table,
    ) {
        Ok(b) => b,
        Err(e) => return Some(Err(e)),
    };
    let main = crate::decl_builder::build_main_host(
        built.table.clone(),
        path.clone(),
        strict_types,
        built.main_num_statics,
    );
    let unit = crate::decl_builder::build_unit_from_decls(built, main, anon_end);

    // Attach main + top-level/nested/closure op arrays.
    if crate::zend_execute::attach_unit_op_arrays(c, path, &unit).is_none() {
        return None;
    }

    // Attach every compiled method and property-hook op array to the
    // builder's hosts.
    {
        let classes = unit.decls.classes.borrow();
        for (join_start, cls_name, cls_line, m_name, is_hook, mut oa, nested) in pending_methods {
            for (key, f) in nested {
                if let Some(idx) = crate::zend_compile::closure_key_index(&key) {
                    crate::zend_execute::attach_closure_body(Some(&unit.decls), idx, f);
                }
            }
            let cls_idx = if let Some(start) = join_start {
                rec.classes.iter().position(|r| r.start == start)
            } else {
                rec.classes
                    .iter()
                    .position(|r| r.name.eq_ignore_ascii_case(&cls_name) && r.line == cls_line)
            };
            let Some(decl) = cls_idx.and_then(|i| classes.get(i)) else {
                // Dead-code-eliminated class (e.g. `assert(false && new class { ... })`):
                // `scan_file_decls` scanned it, but `compile_script_env` folded it away.
                continue;
            };
            let uf = if !is_hook {
                let Some(m) = decl
                    .methods
                    .iter()
                    .find(|m| m.name.as_bytes().eq_ignore_ascii_case(&m_name))
                else {
                    return None;
                };
                &m.func
            } else {
                let rest = m_name.strip_prefix(b"$")?;
                let mut parts = rest.splitn(2, |&b| b == b':');
                let pname = parts.next()?;
                let kind = parts.next()?.strip_prefix(b":")?;
                let p = decl.props.iter().find(|p| p.name.as_bytes() == pname)?;
                let ph = p.hooks.as_ref()?;
                if kind.eq_ignore_ascii_case(b"set") {
                    ph.set.as_ref()?
                } else {
                    ph.get.as_ref()?
                }
            };
            if crate::zend_execute::localize_decls(&mut oa, &unit.decls, &uf.code.decls).is_none() {
                return None;
            }
            oa.statics_of = crate::func::Fun::as_ptr(uf);
            oa.fn_flags = uf.flags;
            let string_ret;
            let ret = match uf.return_type.as_ref() {
                None if !is_hook && m_name.eq_ignore_ascii_case(b"__tostring") => {
                    string_ret = crate::few::One::new(crate::types::TypeDecl::simple(
                        crate::types::mask::STRING,
                    ));
                    Some(&string_ret)
                }
                r => r,
            };
            crate::zend_execute::attach_arg_info(&mut oa, &uf.params, ret);
            let _ = uf.code.zend.set(oa);
        }
    }

    Some(Ok(unit))
}

impl Vm {
    /// The next file compile ([`Vm::compile_source_default`]) keeps its
    /// parse, for [`Vm::compile_zend_ops_for_cache`] to compile the same
    /// file to C's ops from instead of parsing it a second time.
    pub fn keep_next_parse_for_cache(&mut self) {
        self.keep_parse_for_cache = true;
    }

    /// A file's source compiled to C's ops (its methods attached to the old
    /// unit's), if the ported compiler takes it whole.
    fn zend_compile_file(
        &mut self,
        src: &[u8],
        path: &ZStr,
        unit: &CompiledUnit,
        for_cache: bool,
        parsed: Option<Rc<php_parser::Program>>,
        is_eval: bool,
    ) -> Option<crate::zend_compile::ZendCompile> {
        // (Observers, `zend_observer_fcall_*` and the `ZEND_OBSERVER`
        // specialisations of the call handlers, are not ported yet: code
        // on C's ops does not call them.)
        // A script the script cache holds was compiled to C's ops when it
        // was cached (`compile_zend_ops_for_cache`), or not at all: the
        // source read now may not be the one it was compiled from. One
        // opcache did not cache (blacklisted, written just now, its segment
        // full) is compiled as without opcache (`accelerator_orig_compile_file`).
        if !for_cache && unit.in_script_cache.get() {
            return None;
        }
        let p = match parsed {
            Some(p) => p,
            None => Rc::new(
                php_memlimit::as_request(|| self.parse_source(src, is_eval, !is_eval)).ok()?,
            ),
        };
        // opcache's DFA pass with its dead code elimination (passes 6 and
        // 14): what it removes that a script can see.
        let level = self.optimization_level();
        let _dce = crate::zend_compile::DceStatics::new(
            for_cache && level & (1 << 5) != 0 && level & (1 << 13) != 0,
        );
        // Its call-graph pass (passes 6 and 7): the partial applications'
        // constant pre-bound arguments (`zend_dfa_optimize_calls`).
        let _call_graph = crate::zend_compile::CallGraphPass::new(
            for_cache && level & (1 << 5) != 0 && level & (1 << 6) != 0,
        );
        let _zopt = crate::zend_opt::ZendOptLevel::new(if for_cache && !self.opcache_dumps() {
            level
        } else {
            0
        });
        // The class table as this compile starts (keyed by lower-case name),
        // for the lookups below: taken once, asked only for the names the
        // file uses.
        let class_table = (!for_cache).then(|| Rc::new(self.classes.clone()));
        let classes = if let Some(table) = class_table.clone() {
            let unit_decls: Vec<*const crate::class::ClassDecl> =
                unit.decls.classes.borrow().iter().map(Rc::as_ptr).collect();
            crate::zend_compile::ClassLookup(Rc::new(move |lc: &[u8]| {
                match table.get(lc).map(|c| &c.decl) {
                    // Bound early from this file: its statement is nothing
                    // at run time.
                    Some(Some(d)) if unit_decls.contains(&Rc::as_ptr(d)) => {
                        crate::zend_compile::CLASS_USER
                    }
                    // Another file's: known, but this file's statement of
                    // the same name still runs (and fails).
                    Some(Some(_)) => crate::zend_compile::CLASS_USER + 1,
                    Some(None) => crate::zend_compile::CLASS_INTERNAL,
                    None => crate::zend_compile::CLASS_NONE,
                }
            }))
        } else {
            // For the script cache, other files' classes are not known
            // (`ZEND_COMPILE_IGNORE_OTHER_FILES`); the internal ones are,
            // unless a file cache may keep the script
            // (`ZEND_COMPILE_IGNORE_INTERNAL_CLASSES`: an extension may be
            // gone when it is read back).
            let internal = self
                .ini
                .get("opcache.file_cache")
                .is_none_or(<[u8]>::is_empty)
                .then(|| self.internal_class_names());
            crate::zend_compile::ClassLookup(Rc::new(move |lc: &[u8]| {
                if internal.as_ref().is_some_and(|i| i.contains(lc)) {
                    crate::zend_compile::CLASS_INTERNAL
                } else {
                    crate::zend_compile::CLASS_NONE
                }
            }))
        };
        // (`ZEND_COMPILE_NO_CONSTANT_SUBSTITUTION` for the cache.) An
        // internal class's scalar constants.
        let class_const = class_table.map(|table| {
            crate::zend_compile::ClassConstLookup(Rc::new(
                move |lc: &[u8], name: &[u8], _pos: u32| {
                    let c = table.get(lc)?;
                    if c.decl.is_some() {
                        return None;
                    }
                    known_constant(c, name)
                },
            ))
        });
        let class_decl = {
            let table: Vec<(Vec<u8>, u32)> = unit
                .decls
                .classes
                .borrow()
                .iter()
                .map(|d| (d.name.as_bytes().to_ascii_lowercase(), d.line_start))
                .collect();
            // (A name and line two declarations share
            // (`class A {}; class A {}`): told apart by their order, the
            // statements being compiled in the order they were declared.)
            let asked: std::cell::RefCell<Vec<(Vec<u8>, u32, usize)>> =
                std::cell::RefCell::new(Vec::new());
            crate::zend_compile::ClassDeclLookup(Rc::new(move |lc: &[u8], line: u32| {
                let found: Vec<usize> = table
                    .iter()
                    .enumerate()
                    .filter(|(_, (n, l))| n == lc && *l == line)
                    .map(|(i, _)| i)
                    .collect();
                let i = match found.as_slice() {
                    [] => return None,
                    [i] => *i,
                    many => {
                        let mut asked = asked.borrow_mut();
                        let nth = match asked.iter_mut().find(|(n, l, _)| n == lc && *l == line) {
                            Some(e) => {
                                e.2 += 1;
                                e.2
                            }
                            None => {
                                asked.push((lc.to_vec(), line, 0));
                                0
                            }
                        };
                        many[nth % many.len()]
                    }
                };
                u32::try_from(i).ok()
            }))
        };
        let closure_decl = {
            // Each closure of the file by its start byte: its index in the
            // file's table, its bound variables (name, by reference,
            // implicit) in binding order.
            #[allow(clippy::type_complexity)]
            let table: Vec<(u32, u32, Vec<(Vec<u8>, bool, bool)>, ZStr)> = {
                let funcs = unit.decls.functions.borrow();
                unit.decls
                    .closure_starts
                    .borrow()
                    .iter()
                    .filter_map(|&(start, i)| {
                        let f = funcs.get(i as usize)?;
                        let uses = f
                            .uses
                            .iter()
                            .map(|u| (u.name.as_bytes().to_vec(), u.by_ref, u.implicit))
                            .collect();
                        Some((start, i, uses, f.name.clone()))
                    })
                    .collect()
            };
            crate::zend_compile::ClosureDeclLookup(Rc::new(move |start: u32| {
                table
                    .iter()
                    .find(|(s, _, _, _)| *s == start)
                    .map(|(_, i, u, n)| (*i, u.clone(), n.clone()))
            }))
        };
        let env_classes = Some(classes.clone());
        // The user functions declared before, as for the class table above.
        let user_fns = (!for_cache).then(|| {
            let table = Rc::new(self.functions.clone());
            crate::zend_compile::UserLookup(Rc::new(move |lc: &[u8]| known_user(table.get(lc)?)))
        });
        let env = crate::zend_compile::ZendCompile::env(
            Some(self.zend_internal_lookup()),
            Some(self.ct_constants()),
            Some(path.clone()),
            Some(classes),
            Some(class_decl),
            class_const,
        );
        let mut env = env;
        env.user_fns = user_fns;
        // The request-wide anonymous-class counter: this file's passes
        // start from the VM's current value (the old compiler has written
        // its own final value back by here; a merged pass reads the same
        // field before the file's compile) and the passes' final value
        // writes back when the file ends (`UnitMeta.anon_end`).
        env.anon_base = self.anon_counter;
        env.anon_next = self.anon_counter;
        env.closure_decl = Some(closure_decl);
        // Each function the file declares by lower-case name and line: its
        // index in the file's table, which `ZEND_DECLARE_FUNCTION` of one
        // declared inside a block or a function binds. (A name and line
        // two declarations share is not found.)
        env.func_decl = {
            let table: Vec<(Vec<u8>, u32)> = unit
                .decls
                .functions
                .borrow()
                .iter()
                .map(|f| (f.name.as_bytes().to_ascii_lowercase(), f.line_start))
                .collect();
            Some(crate::zend_compile::ClassDeclLookup(Rc::new(
                move |lc: &[u8], line: u32| {
                    let mut found = table
                        .iter()
                        .enumerate()
                        .filter(|(_, (n, l))| n == lc && *l == line);
                    let (i, _) = found.next()?;
                    if found.next().is_some() {
                        return None;
                    }
                    u32::try_from(i).ok()
                },
            )))
        };
        env.anon_class = {
            let table: Vec<(u32, Vec<u8>, Option<Vec<u8>>)> = {
                let classes = unit.decls.classes.borrow();
                unit.decls
                    .anon_class_starts
                    .borrow()
                    .iter()
                    .filter_map(|&(start, i)| {
                        let d = classes.get(i as usize)?;
                        let parent = d.parent.as_ref().map(|p| p.as_bytes().to_ascii_lowercase());
                        Some((start, d.name.as_bytes().to_vec(), parent))
                    })
                    .collect()
            };
            Some(crate::zend_compile::AnonClassLookup(Rc::new(
                move |start: u32| {
                    table
                        .iter()
                        .find(|(s, _, _)| *s == start)
                        .map(|(_, n, p)| (n.clone(), p.clone()))
                },
            )))
        };
        // `declare(strict_types=1)`: the file's mode, which every op array
        // compiled from it carries.
        env.strict_types = unit.main.code.strict_types;
        // `eval()`'d code (`ZEND_EVAL_CODE`): its end returns null.
        env.is_eval = is_eval;
        env.halt_offset = p.halt_compiler_offset.and_then(|o| i64::try_from(o).ok());
        env.assertions = Some(self.ini.get_long("zend.assertions"));
        // The static calls to a class named by a literal, bound where C's
        // compile finds the class (`zend_compile_static_call`): the file's
        // own top-level classes as their declarations bind them, and the
        // classes declared before (this file's, bound by the old unit, left
        // to the file's table).
        {
            let internal_methods = !for_cache
                || self
                    .ini
                    .get("opcache.file_cache")
                    .is_none_or(<[u8]>::is_empty);
            let table = Rc::new(self.classes.clone());
            let unit_decls: Vec<*const crate::class::ClassDecl> =
                unit.decls.classes.borrow().iter().map(Rc::as_ptr).collect();
            let others =
                crate::zend_compile::OtherClassMethods(Rc::new(move |c: &[u8], m: &[u8]| {
                    let cls = table.get(c)?;
                    let allowed = match &cls.decl {
                        None => internal_methods,
                        Some(d) => !for_cache && !unit_decls.contains(&Rc::as_ptr(d)),
                    };
                    if !allowed {
                        return None;
                    }
                    if m == b"__construct" {
                        return crate::zend_compile::known_ctor(cls);
                    }
                    crate::zend_compile::known_method(cls.find_method(m)?)
                }));
            let top: Vec<(&php_parser::ast::ClassDecl, crate::zend_compile::NsCtx)> =
                crate::zend_compile::file_classes(&p.statements)
                    .into_iter()
                    .filter(|(_, _, top)| *top)
                    .filter_map(|(st, ns, _)| match &st.kind {
                        php_parser::ast::StmtKind::Class(d) => Some((&**d, ns)),
                        _ => None,
                    })
                    .collect();
            env.method_on_zend = Some(crate::zend_compile::static_method_lookup(
                crate::zend_compile::ct_bound_classes(
                    top.iter().map(|(d, ns)| (*d, ns)),
                    env_classes.as_ref(),
                )
                .into(),
                Some(others),
            ));
        }
        {
            let mut fenv = env.method_env();
            fenv.declared = std::rc::Rc::new(crate::zend_compile::file_functions(&p.statements));
            // The file's class statements, then its anonymous classes
            // (each found by its start byte, as `ZEND_DECLARE_ANON_CLASS`
            // finds it).
            let anon = crate::zend_compile::file_anon_classes(&p.statements);
            let mut classes: Vec<(&php_parser::ast::ClassDecl, _, bool, Option<u32>, u32)> =
                Vec::new();
            for (st, ns, top) in crate::zend_compile::file_classes(&p.statements) {
                if let php_parser::ast::StmtKind::Class(d) = &st.kind {
                    classes.push((&**d, ns, top, None, st.span.line));
                }
            }
            // The named classes declared in a closure's or a method's body
            // (found as the anonymous ones are, by a walk of the whole
            // file).
            let known: Vec<usize> = classes
                .iter()
                .map(|(d, ..)| std::ptr::from_ref::<php_parser::ast::ClassDecl>(*d) as usize)
                .collect();
            let inner = crate::zend_compile::file_inner_classes(&p.statements, &known);
            for (d, ns) in &inner {
                classes.push((d, ns.clone(), false, None, d.span.line));
            }
            for (d, ns) in &anon {
                classes.push((d, ns.clone(), false, Some(d.span.start), d.span.line));
            }
            for (d, ns, _, anon_start, line) in classes {
                // A trait's methods are compiled with the scope not known
                // (`self` is the using class): each class using the trait
                // runs a copy of one with its own scope
                // (`zend_add_trait_method`, `Code::zend_op_array_of`).
                let is_trait = d.kind == php_parser::ast::ClassKind::Trait;
                let found = if let Some(start) = anon_start {
                    // An anonymous class: its generated name.
                    let i = unit
                        .decls
                        .anon_class_starts
                        .borrow()
                        .iter()
                        .find(|(s, _)| *s == start)
                        .map(|(_, i)| *i);
                    i.and_then(|i| unit.decls.classes.borrow().get(i as usize).cloned())
                        .map(|decl| (decl.name.as_bytes().to_vec(), decl))
                } else {
                    // Its name in its namespace (`zend_prefix_with_ns`).
                    d.name.as_ref().and_then(|name| {
                        let full = ns.prefix_with_ns(&name.name);
                        unit.decls
                            .classes
                            .borrow()
                            .iter()
                            .find(|cd| {
                                cd.name.as_bytes().eq_ignore_ascii_case(&full)
                                    && cd.line_start == line
                            })
                            .cloned()
                            .map(|decl| (full, decl))
                    })
                };
                let Some((full, decl)) = found else {
                    continue;
                };
                let lc = full.to_ascii_lowercase();
                let mut menv = fenv.method_env();
                menv.ns = ns;
                menv.class_name = Some(ZStr::from(full));
                menv.in_trait = is_trait;
                // `FC(declarables).ticks` where the class is declared.
                menv.ticks = crate::zend_compile::file_ticks_at(&p.statements, d.span.start);
                // The class's methods as each is compiled: added before its
                // body (`zend_begin_method_decl`), on C's ops once built.
                let class_methods = crate::zend_compile::ClassMethods::default();
                menv.class_methods = class_methods.clone();
                // Its constants as each is declared (`constants_table`): the
                // value a fetch of one is substituted by, when it folds.
                let class_consts = crate::zend_compile::ClassConsts::default();
                menv.class_consts = class_consts.clone();
                for m in &d.members {
                    match &m.kind {
                        // (A trait's constants are not substituted: its
                        // `self` is not known.)
                        php_parser::ast::ClassMemberKind::Const(_) if is_trait => continue,
                        php_parser::ast::ClassMemberKind::Const(g) => {
                            let deprecated = menv.has_deprecated_attribute(&g.attributes);
                            for c in &g.consts {
                                // (The declaration's own array where it is
                                // the same value: each literal one more
                                // holder of it, as in C.)
                                let value =
                                    menv.class_const_value(&c.value, g.ty.as_ref()).map(|v| {
                                        decl.consts
                                            .iter()
                                            .find(|k| k.name.as_bytes() == &c.name.name[..])
                                            .and_then(|k| match &k.value {
                                                crate::class::ConstExpr::Value(w)
                                                    if w.as_array().is_some()
                                                        && php_runtime::ops::is_identical(
                                                            w, &v,
                                                        )
                                                        .unwrap_or(false) =>
                                                {
                                                    Some(w.clone())
                                                }
                                                _ => None,
                                            })
                                            .unwrap_or(v)
                                    });
                                class_consts
                                    .borrow_mut()
                                    .push(crate::zend_compile::ClassConstCt {
                                        name: c.name.name.to_vec(),
                                        value,
                                        deprecated,
                                    });
                            }
                            continue;
                        }
                        // (An enum case's value is an object: never
                        // substituted.)
                        php_parser::ast::ClassMemberKind::EnumCase(ec) => {
                            class_consts
                                .borrow_mut()
                                .push(crate::zend_compile::ClassConstCt {
                                    name: ec.name.name.to_vec(),
                                    value: None,
                                    deprecated: false,
                                });
                            continue;
                        }
                        _ => {}
                    }
                    let php_parser::ast::ClassMemberKind::Method(md) = &m.kind else {
                        continue;
                    };
                    let call_notice = menv.has_call_attribute(&md.attributes);
                    class_methods
                        .borrow_mut()
                        .push(crate::zend_compile::ClassMethod {
                            lc: md.name.name.to_ascii_lowercase(),
                            bound: md.modifiers.intersects(
                                php_parser::ast::Modifiers::PRIVATE
                                    | php_parser::ast::Modifiers::FINAL,
                            ),
                            ref_params: (
                                md.params.iter().map(|p| p.by_ref).collect(),
                                md.params.last().is_some_and(|p| p.variadic),
                            ),
                            names: crate::zend_compile::param_names(&md.params),
                            // (Its own calls of itself: it is on C's ops if
                            // it compiles. One with `#[\Deprecated]` or
                            // `#[\NoDiscard]` is called by `ZEND_DO_FCALL`,
                            // which raises its notice: not bound.)
                            on_zend: !call_notice,
                        });
                    // On the old ops unless it is attached below.
                    let mark_old = || {
                        if let Some(e) = class_methods.borrow_mut().last_mut() {
                            e.on_zend = false;
                        }
                    };
                    crate::zend_compile::reset_unsupported();
                    let Ok(mut mc) = menv.compile_method(&lc, md) else {
                        mark_old();
                        // A method that does not compile stays on the old
                        // ops (`BUZZS_ZEND_OPS_LOG` names it; an abstract
                        // one has no code).
                        if md.body.is_none() {
                            continue;
                        }
                        zend_ops_log(&format!(
                            "{}\tmethod {}::{}\tline {}\tsite {}\t{}",
                            path.to_string_lossy(),
                            php_runtime::message::text(&full_name_of(&lc, &d.name)),
                            php_runtime::message::text(&md.name.name),
                            crate::zend_compile::unsupported_line().max(md.span.line),
                            crate::zend_compile::unsupported_site(),
                            crate::zend_compile::unsupported_what()
                        ));
                        continue;
                    };
                    // The method body's own nested declarations (a function,
                    // class, closure or anonymous class declared inside it)
                    // merge into the file's method record: the old compiler
                    // pushes a method body's table to the unit's as it
                    // compiles. Taken before `build_op_array` consumes `mc`.
                    fenv.merge_record(mc.take_record());
                    // The anonymous-class numbers the method's body
                    // consumed continue with the next method of the class
                    // (taken before `build_op_array` consumes `mc`).
                    menv.anon_next = mc.anon_next;
                    let mut none = Vec::new();
                    let Some(mut oa) = crate::zend_execute::build_op_array(mc, path, &mut none)
                    else {
                        mark_old();
                        continue;
                    };
                    // The method's closures' bodies.
                    for (key, f) in none {
                        if let Some(idx) = crate::zend_compile::closure_key_index(&key) {
                            crate::zend_execute::attach_closure_body(Some(&unit.decls), idx, f);
                        }
                    }
                    if let Some(old) = decl
                        .methods
                        .iter()
                        .find(|om| om.name.as_bytes().eq_ignore_ascii_case(&md.name.name))
                    {
                        // Its declarations: those nested in it
                        // (`dynamic_func_defs`).
                        if crate::zend_execute::localize_decls(
                            &mut oa,
                            &unit.decls,
                            &old.func.code.decls,
                        )
                        .is_none()
                        {
                            mark_old();
                            continue;
                        }
                        oa.statics_of = crate::func::Fun::as_ptr(&old.func);
                        oa.fn_flags = old.func.flags;
                        let string_ret;
                        let ret = match old.func.return_type.as_ref() {
                            None if md.name.name.eq_ignore_ascii_case(b"__tostring") => {
                                string_ret = crate::few::One::new(crate::types::TypeDecl::simple(
                                    crate::types::mask::STRING,
                                ));
                                Some(&string_ret)
                            }
                            r => r,
                        };
                        crate::zend_execute::attach_arg_info(&mut oa, &old.func.params, ret);
                        if old.func.code.zend.set(oa).is_ok() {
                            continue;
                        }
                    }
                    mark_old();
                }
                // The class's property hooks (`zend_compile_property_hooks`),
                // a promoted constructor parameter's among them: each the
                // method `$prop::get` / `$prop::set`, on C's ops where it
                // compiles, attached to the old unit's hook.
                let mut hooked: Vec<(
                    &[u8],
                    Option<&php_parser::ast::Type>,
                    &[php_parser::ast::PropertyHook],
                )> = Vec::new();
                for m in &d.members {
                    match &m.kind {
                        php_parser::ast::ClassMemberKind::Property(pg) => {
                            for p in &pg.props {
                                if let Some(h) = &p.hooks {
                                    hooked.push((&p.name.name[..], pg.ty.as_ref(), h));
                                }
                            }
                        }
                        php_parser::ast::ClassMemberKind::Method(md) => {
                            for p in &md.params {
                                if let Some(h) = &p.hooks {
                                    hooked.push((&p.name.name[..], p.ty.as_ref(), h));
                                }
                            }
                        }
                        _ => {}
                    }
                }
                for (pname, ty, hooks) in hooked {
                    let Some(old) = decl
                        .props
                        .iter()
                        .find(|op| op.name.as_bytes() == pname)
                        .and_then(|op| op.hooks.clone())
                    else {
                        continue;
                    };
                    for h in hooks {
                        let Some(md) = crate::zend_compile::hook_as_method(pname, ty, h) else {
                            continue;
                        };
                        let set = h.name.name.eq_ignore_ascii_case(b"set");
                        let Some(uf) = (if set { &old.set } else { &old.get }).as_ref() else {
                            continue;
                        };
                        crate::zend_compile::reset_unsupported();
                        let Ok(mut mc) = menv.compile_method(&lc, &md) else {
                            zend_ops_log(&format!(
                                "{}\tmethod {}::{}\tline {}\tsite {}\t{}",
                                path.to_string_lossy(),
                                php_runtime::message::text(&full_name_of(&lc, &d.name)),
                                php_runtime::message::text(&md.name.name),
                                crate::zend_compile::unsupported_line().max(md.span.line),
                                crate::zend_compile::unsupported_site(),
                                crate::zend_compile::unsupported_what()
                            ));
                            continue;
                        };
                        // (As a method's: the hook's body's own nested
                        // declarations merge into the file's method record.)
                        fenv.merge_record(mc.take_record());
                        // (As a method's: the numbers its body consumed
                        // continue with the next hook.)
                        menv.anon_next = mc.anon_next;
                        let mut none = Vec::new();
                        let Some(mut oa) = crate::zend_execute::build_op_array(mc, path, &mut none)
                        else {
                            continue;
                        };
                        // The hook's closures' bodies.
                        for (key, f) in none {
                            if let Some(idx) = crate::zend_compile::closure_key_index(&key) {
                                crate::zend_execute::attach_closure_body(Some(&unit.decls), idx, f);
                            }
                        }
                        if crate::zend_execute::localize_decls(&mut oa, &unit.decls, &uf.code.decls)
                            .is_none()
                        {
                            continue;
                        }
                        oa.statics_of = crate::func::Fun::as_ptr(uf);
                        oa.fn_flags = uf.flags;
                        crate::zend_execute::attach_arg_info(
                            &mut oa,
                            &uf.params,
                            uf.return_type.as_ref(),
                        );
                        let _ = uf.code.zend.set(oa);
                    }
                }
                // The class's methods and hooks are done: the anonymous-class
                // numbers they consumed continue with the next class.
                fenv.anon_next = menv.anon_next;
            }
            // The file's method record — every declaration nested in the
            // file's class methods — joins the file's record here, before
            // the top-level statements compile into it (the old compiler's
            // unit table carries a method body's declarations too).
            env.merge_record(fenv.take_record());
            // The main script's pass continues from the counter the file's
            // methods consumed: the passes run methods-first, so a method
            // body's anonymous classes take their numbers before the
            // top-level statements' (the numbers only need to be unique —
            // `ZEND_DECLARE_ANON_CLASS` matches by name).
            env.anon_next = fenv.anon_next;
        }
        let mut env = env;
        env.early_bound = {
            // This file's class statements whose declaration is the class
            // now bound under that name (none for the script cache: each
            // is `ZEND_DECLARE_CLASS`, which does nothing for a class a
            // request bound early).
            let bound: Vec<(Vec<u8>, u32)> = unit
                .decls
                .classes
                .borrow()
                .iter()
                .filter(|d| {
                    !for_cache
                        && self
                            .classes
                            .get(d.name.to_ascii_lowercase().as_bytes())
                            .and_then(|c| c.decl.as_ref())
                            .is_some_and(|cd| Rc::ptr_eq(cd, d))
                })
                .map(|d| (d.name.as_bytes().to_ascii_lowercase(), d.line_start))
                .collect();
            // A name and line two of the file's declarations share (`class
            // A {} class A {}`): neither statement is known as the bound one.
            let shared: Vec<(Vec<u8>, u32)> = {
                let all: Vec<(Vec<u8>, u32)> = unit
                    .decls
                    .classes
                    .borrow()
                    .iter()
                    .map(|d| (d.name.as_bytes().to_ascii_lowercase(), d.line_start))
                    .collect();
                all.iter()
                    .filter(|k| all.iter().filter(|o| o == k).count() > 1)
                    .cloned()
                    .collect()
            };
            Some(crate::zend_compile::ClassDeclLookup(Rc::new(
                move |lc: &[u8], line: u32| {
                    (bound.iter().any(|(n, l)| n == lc && *l == line)
                        && !shared.iter().any(|(n, l)| n == lc && *l == line))
                    .then_some(0)
                },
            )))
        };
        let compiled = crate::zend_compile::ZendCompile::compile_script_env(&p.statements, env);
        if let Some(log) = std::env::var_os("BUZZS_ZEND_OPS_LOG") {
            // One line per script: whether it compiled whole to C's ops, or
            // the line of the first statement that did not.
            use std::io::Write as _;
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(log)
            {
                let what = if compiled.is_ok() {
                    "whole".to_string()
                } else {
                    format!(
                        "line {}\tsite {}\t{}",
                        crate::zend_compile::unsupported_line(),
                        crate::zend_compile::unsupported_site(),
                        crate::zend_compile::unsupported_what()
                    )
                };
                // One write per line: parallel processes append to one log
                // (O_APPEND keeps each write whole).
                let line = format!("{}\t{what}\n", path.to_string_lossy());
                let _ = f.write_all(line.as_bytes());
            }
        }
        if compiled.is_err() && std::env::var_os("BUZZS_ZEND_OPS_WHY").is_some() {
            eprintln!(
                "zend ops: not compiled whole (line {}, zend_compile.rs:{})",
                crate::zend_compile::unsupported_line(),
                crate::zend_compile::unsupported_site()
            );
        }
        let c = compiled.ok()?;
        if std::env::var_os("BUZZS_ZEND_OPS_DUMP").is_some() {
            dump_zend_ops(&c);
        }
        Some(c)
    }

    /// Handles a throw escaping the top-level script.
    pub(crate) fn handle_top_throw(&mut self, t: Throw) -> Result<(), Throw> {
        match t {
            Throw::Exception(e) => self.uncaught_exception(e),
            other => Err(other),
        }
    }

    /// Whether the source filter may rewrite what is read from `path`; a
    /// script cache must then not serve it.
    /// Whether the source filter may rewrite what is read of `path`.
    #[must_use]
    pub fn source_filter_may_rewrite(&self, path: &ZStr) -> bool {
        self.source_filter.is_some() && self.source_filter_probe.is_none_or(|probe| probe(path))
    }

    /// Whether `name` resolves (`zend_resolve_path`) to a file that was
    /// included before: what `include_once` asks before it opens anything.
    #[must_use]
    pub fn already_included(&self, name: &[u8]) -> bool {
        self.resolve_include_path(name).is_some_and(|p| {
            use std::os::unix::ffi::OsStrExt;
            self.included_set
                .contains(&ZStr::from(p.as_os_str().as_bytes()))
        })
    }

    fn resolve_include_path(&self, name: &[u8]) -> Option<std::path::PathBuf> {
        use std::os::unix::ffi::OsStrExt;
        let p = std::path::Path::new(std::ffi::OsStr::from_bytes(name));
        if name.is_empty() {
            return None;
        }
        let is_relative_explicit = name.starts_with(b"./") || name.starts_with(b"../");
        if p.is_absolute() || is_relative_explicit {
            let cand = php_support::vcwd::resolve(p);
            return cand.is_file().then_some(cand);
        }
        let ip = self
            .ini
            .get("include_path")
            .map_or_else(|| b".".to_vec(), <[u8]>::to_vec);
        for dir in ip.split(|&c| c == b':') {
            if dir.is_empty() {
                continue;
            }
            let d = std::path::Path::new(std::ffi::OsStr::from_bytes(dir));
            let cand = php_support::vcwd::resolve(&d.join(p));
            if cand.is_file() {
                return Some(cand);
            }
        }
        // The directory of the executing script.
        let (file, _) = self.current_location();
        let fb = file.as_bytes();
        if let Some(pos) = fb.iter().rposition(|&c| c == b'/') {
            let d = std::path::Path::new(std::ffi::OsStr::from_bytes(&fb[..pos]));
            let cand = php_support::vcwd::resolve(&d.join(p));
            if cand.is_file() {
                return Some(cand);
            }
        }
        None
    }

    /// The value of an include that runs nothing (an `_once` already
    /// included, a failure): the including frame's temporary `dst`, or, for
    /// an include a function on C's ops makes, the value it returns
    /// (`Vm::zend_include_in_function`).
    fn include_result(&mut self, dst: u32, v: Value) {
        if self.include_setup.ctx.is_some() {
            self.include_setup.value = Some(v);
        } else {
            self.set_tmp(dst, v);
        }
    }

    /// Whether the code running now is of a file with an absolute path (not
    /// one in a phar, whose includes look there first).
    fn plain_file_runs(&self) -> bool {
        let ex = self.current_execute_data;
        // SAFETY: the frame of the running op, on C's ops.
        unsafe {
            !ex.is_null()
                && crate::zend_execute::is_user_code((*ex).func)
                && (*(*ex).func.cast::<crate::zend_execute::OpArray>())
                    .filename
                    .as_bytes()
                    .first()
                    == Some(&b'/')
        }
    }

    /// The usual include, of a file the script cache holds, asked of the
    /// cache: every class of an application comes this way.
    #[inline]
    fn quick_include(&mut self, kind: IncludeKind, v: &Value) -> QuickInclude {
        if kind == IncludeKind::Eval || !self.url_openers_only || !self.plain_file_runs() {
            return QuickInclude::No;
        }
        let (Some(hook), Some(s)) = (QUICK_INCLUDE_HOOK.with(std::cell::Cell::get), v.as_str())
        else {
            return QuickInclude::No;
        };
        let once = matches!(kind, IncludeKind::IncludeOnce | IncludeKind::RequireOnce);
        hook(self, s, once)
    }

    /// Installs a unit [`Vm::quick_include`] answered with.
    #[inline]
    fn install_quick_unit(&mut self, unit: &Rc<CompiledUnit>) {
        unit.clear_runtime_caches();
        self.install_persistent_unit(unit, &unit.brief().code.filename);
    }

    /// `include`/`require`/`eval`. Returns `true` if a frame was pushed.
    pub(crate) fn op_include(&mut self, kind: IncludeKind, v: Value, dst: u32) -> VmResult<bool> {
        match self.quick_include(kind, &v) {
            QuickInclude::No => self.op_include_full(kind, &v, dst),
            QuickInclude::Included => {
                self.include_result(dst, Value::Bool(true));
                Ok(false)
            }
            QuickInclude::Unit(unit) => {
                self.install_quick_unit(&unit);
                self.declare_hoisted(&unit)?;
                self.push_include_frame(&unit, FrameKind::Include, dst, Some(include_name(kind)));
                Ok(true)
            }
        }
    }

    /// [`Vm::op_include`] of a file the script cache does not answer for by
    /// itself, with every case.
    #[inline(never)]
    #[allow(clippy::too_many_lines)]
    fn op_include_full(&mut self, kind: IncludeKind, v: &Value, dst: u32) -> VmResult<bool> {
        let s = self.to_zstr(v)?;
        if kind == IncludeKind::Eval {
            let (file, line) = self.current_location();
            let fname = ZStr::from_message(&format!(
                "{}({}) : eval()'d code",
                file.to_string_lossy(),
                line
            ));
            if let Some(unit) = self.kept_eval(s.as_bytes(), &fname) {
                self.declare_hoisted(&unit)?;
                self.push_include_frame(&unit, FrameKind::Eval, dst, None);
                return Ok(true);
            }
            let src: Rc<[u8]> = Rc::from(s.as_bytes());
            let usage = php_memlimit::usage();
            let unit = match self.compile_source(src.clone(), &fname, true, false)? {
                CompileOutcome::Ok(u) => {
                    let cost = php_memlimit::usage().saturating_sub(usage);
                    if let Some(asked) = self.eval_asked.take() {
                        self.keep_eval(&src, &fname, &u, asked, cost);
                    }
                    u
                }
                CompileOutcome::ParseError(e) => return Err(Throw::Exception(e)),
                CompileOutcome::Fatal => return Err(Throw::Fatal),
            };
            self.declare_hoisted(&unit)?;
            // From code on C's ops: the code kept for its compile to C's
            // ops too (`Vm::zend_include_op_array`).
            if self.include_setup.running {
                self.include_setup.src = Some((unit.clone(), src, fname.clone()));
            }
            self.push_include_frame(&unit, FrameKind::Eval, dst, None);
            return Ok(true);
        }
        let kind_name = include_name(kind);
        let name = s.as_bytes();
        // (`contains` reads words, `position` bytes: ~400 instructions for
        // the path of a class file.)
        if name.contains(&0) {
            // `zend_str_has_nul_byte`: not opened, and named as a C string.
            let shown = name.split(|&b| b == 0).next().unwrap_or_default();
            return self.include_failed(kind, kind_name, &ZStr::from(shown), dst);
        }
        if name.is_empty() && matches!(kind, IncludeKind::Include | IncludeKind::Require) {
            return Err(self.make_throw("ValueError", "Path must not be empty"));
        }
        // Extension opener (stream wrappers, include_path entries such as
        // `phar://`): `php_stream_open_for_zend_ex`.
        if let Some(opener) = self.include_opener {
            // A docref error raised while the opener reads (a user filter's
            // leftover buckets) is the include's: `include(): ...`.
            let depth = self.frames.len();
            let prev = self.including.replace((depth, kind_name, s.clone()));
            let opened = opener(self, name, kind_name);
            self.including = prev;
            match opened? {
                crate::ext::IncludeOpen::Opened {
                    source,
                    opened_path,
                } => {
                    let uncacheable = is_uncacheable_stream_path(name);
                    return self.include_source(
                        kind,
                        kind_name,
                        source,
                        opened_path,
                        dst,
                        uncacheable,
                    );
                }
                crate::ext::IncludeOpen::Failed => {
                    return self.include_failed(kind, kind_name, &s, dst);
                }
                crate::ext::IncludeOpen::NotHandled => {}
            }
        }
        // A script cache is asked for the include name before resolving it on
        // disk (`persistent_zend_resolve_path` / `accel_make_persistent_key`):
        // a hit costs no `realpath` or `stat`, and `include_once` checks
        // `included_set` against the cached full path before counting a hit.
        let mut asked: Option<&[u8]> = None;
        if !name.is_empty() {
            if let Some(resolve_hook) = PRECOMPILED_RESOLVE_HOOK.with(std::cell::Cell::get) {
                if let Some(cached_path) = resolve_hook(self, &s) {
                    if matches!(kind, IncludeKind::IncludeOnce | IncludeKind::RequireOnce)
                        && self.included_set.contains(&cached_path)
                    {
                        self.include_result(dst, Value::Bool(true));
                        return Ok(false);
                    }
                    if !self.source_filter_may_rewrite(&cached_path) {
                        if let Some(hook) = PRECOMPILED_HOOK.with(std::cell::Cell::get) {
                            if let Some(unit) = hook(self, &s)? {
                                let path = unit.main.code.filename.clone();
                                return self.include_cached(kind, kind_name, &unit, path, dst);
                            }
                            if cached_path.as_bytes() == name {
                                asked = Some(name);
                            }
                        }
                    }
                }
            } else if is_normalized_absolute(name) {
                if matches!(kind, IncludeKind::IncludeOnce | IncludeKind::RequireOnce)
                    && self.included_set.contains(&s)
                {
                    self.include_result(dst, Value::Bool(true));
                    return Ok(false);
                }
                if !self.source_filter_may_rewrite(&s) {
                    if let Some(hook) = PRECOMPILED_HOOK.with(std::cell::Cell::get) {
                        if let Some(unit) = hook(self, &s)? {
                            let path = unit.main.code.filename.clone();
                            return self.include_cached(kind, kind_name, &unit, path, dst);
                        }
                        asked = Some(name);
                    }
                }
            }
        }
        let resolved = self.resolve_include_path(name);
        let Some(path) = resolved else {
            if !name.is_empty() {
                if let Some(hook) = CACHED_INCLUDE_HOOK.with(std::cell::Cell::get) {
                    if let Some((path, unit)) = hook(self, name)? {
                        return self.include_cached(kind, kind_name, &unit, path, dst);
                    }
                }
            }
            self.include_warning(
                kind_name,
                name,
                "Failed to open stream: No such file or directory",
            )?;
            return self.include_failed(kind, kind_name, &s, dst);
        };
        use std::os::unix::ffi::OsStrExt;
        let real_z = ZStr::from(opened_path(&path).as_os_str().as_bytes());
        if matches!(kind, IncludeKind::IncludeOnce | IncludeKind::RequireOnce)
            && self.included_set.contains(&real_z)
        {
            self.include_result(dst, Value::Bool(true));
            return Ok(false);
        }
        // A script cache serves the include without the file being read,
        // unless the source filter may rewrite what would be read. It is
        // not asked twice for the same path.
        if asked != Some(real_z.as_bytes()) && !self.source_filter_may_rewrite(&real_z) {
            if let Some(hook) = PRECOMPILED_HOOK.with(std::cell::Cell::get) {
                if let Some(unit) = hook(self, &real_z)? {
                    if self.included_set.insert(real_z.clone()) {
                        self.included.push(real_z);
                    }
                    self.declare_hoisted(&unit)?;
                    self.push_include_frame(&unit, FrameKind::Include, dst, Some(kind_name));
                    return Ok(true);
                }
            }
            // With no script-cache extension optimizing this SAPI, the VM's
            // own cache serves the include: the unit compiled when the file
            // was last read, still valid while the file's stamp is unchanged
            // (opcache's default timestamp validation).
            if !self.opcache_optimizes() {
                if let Some(cached) = self.script_cache.get(&real_z) {
                    if cached.fresh(&path) && self.ct_asked_holds(&cached.unit) {
                        let unit = cached.unit.clone();
                        // The unit's run-time caches hold the request that
                        // last ran it (its classes, its constants): cleared,
                        // as opcache's hit does, or a cached `A::LIST` in a
                        // property default answers with an `A` this request
                        // never declared.
                        unit.clear_runtime_caches();
                        if self.install_cached_unit(&unit, &real_z) {
                            if self.included_set.insert(real_z.clone()) {
                                self.included.push(real_z);
                            }
                            self.declare_hoisted(&unit)?;
                            self.push_include_frame(
                                &unit,
                                FrameKind::Include,
                                dst,
                                Some(kind_name),
                            );
                            return Ok(true);
                        }
                    }
                }
            }
        }
        // Read straight into the shared buffer the compiler keeps, unless
        // the source filter (which takes a `Vec`) may rewrite it.
        let filtered = self.source_filter_may_rewrite(&real_z);
        let read = if filtered {
            std::fs::read(&path).map(Ok)
        } else {
            read_shared(&path).map(Err)
        };
        let src = match read {
            Ok(s) => s,
            Err(e) => {
                // strerror() text, without Rust's " (os error N)" suffix.
                let text = e.to_string();
                let text = text.split(" (os error").next().unwrap_or_default();
                self.include_warning(kind_name, name, &format!("Failed to open stream: {text}"))?;
                return self.include_failed(kind, kind_name, &s, dst);
            }
        };
        // The unit is compiled under the opened path, as `open_file_for_scanning`
        // uses `file_handle->opened_path` when there is one: `__FILE__`,
        // `__DIR__`, reflection's `getFileName()`, backtraces and messages
        // all show the resolved path, not the `..`/symlink spelling used.
        if self.included_set.insert(real_z.clone()) {
            self.included.push(real_z.clone());
        }
        let src = match src {
            Ok(v) => Rc::from(self.filter_source(&real_z, v)?),
            Err(shared) => shared,
        };
        let zend_src = self.include_setup.running.then(|| src.clone());
        COMPILING_INCLUDE.with(|c| c.set(true));
        let compiled = self.compile_read_file(src, &real_z);
        COMPILING_INCLUDE.with(|c| c.set(false));
        let unit = match compiled? {
            CompileOutcome::Ok(u) => u,
            CompileOutcome::ParseError(e) => return Err(Throw::Exception(e)),
            CompileOutcome::Fatal => return Err(Throw::Fatal),
        };
        // An include from code on C's ops: the source kept for compiling
        // the file to C's ops too (`zend_include`).
        if let Some(zs) = zend_src {
            self.include_setup.src = Some((unit.clone(), zs, real_z.clone()));
        }
        // File the unit into the VM's own script cache (only when nothing
        // else's script cache is in charge and no source filter rewrote
        // what was read): the next include of the file skips the read and
        // compile while its stamp is unchanged. Only units whose literals
        // were permanentized at compile (`declares_anything`, as
        // `install_cached_unit`'s registration requires) are kept, so a
        // cached unit is always sound after the request scope it was
        // compiled in.
        // A unit with a closure declaration that caches its object
        // (`reuse::declaration_cached`: a static closure binding nothing)
        // is not kept: without opcache each include compiles the file
        // again, so its closures are new declarations with caches of their
        // own (two includes' `static fn` are two objects); a kept unit
        // would hand the second include the first one's cached closure.
        if !self.opcache_optimizes()
            && !self.source_filter_may_rewrite(&real_z)
            && declares_anything(&unit)
            && !unit
                .decls
                .functions
                .borrow()
                .iter()
                .any(|f| reuse::declaration_cached(f))
        {
            if let Ok(md) = std::fs::metadata(&path) {
                self.script_cache.insert(
                    real_z.clone(),
                    CachedScript {
                        stamp: ScriptStamp::of(&md),
                        unit: unit.clone(),
                    },
                );
            }
        }
        self.declare_hoisted(&unit)?;
        self.push_include_frame(&unit, FrameKind::Include, dst, Some(kind_name));
        Ok(true)
    }

    /// Runs a unit a script cache served for `path`.
    fn include_cached(
        &mut self,
        kind: IncludeKind,
        kind_name: &str,
        unit: &Rc<CompiledUnit>,
        path: ZStr,
        dst: u32,
    ) -> VmResult<bool> {
        if matches!(kind, IncludeKind::IncludeOnce | IncludeKind::RequireOnce)
            && self.included_set.contains(&path)
        {
            self.include_result(dst, Value::Bool(true));
            return Ok(false);
        }
        if self.included_set.insert(path.clone()) {
            self.included.push(path);
        }
        self.declare_hoisted(unit)?;
        self.push_include_frame(unit, FrameKind::Include, dst, Some(kind_name));
        Ok(true)
    }

    /// Includes already-opened source (from an opener hook).
    fn include_source(
        &mut self,
        kind: IncludeKind,
        kind_name: &str,
        src: Vec<u8>,
        path: ZStr,
        dst: u32,
        uncacheable: bool,
    ) -> VmResult<bool> {
        if matches!(kind, IncludeKind::IncludeOnce | IncludeKind::RequireOnce)
            && self.included_set.contains(&path)
        {
            self.include_result(dst, Value::Bool(true));
            return Ok(false);
        }
        if self.included_set.insert(path.clone()) {
            self.included.push(path.clone());
        }
        let src: Rc<[u8]> = Rc::from(self.filter_source(&path, src)?);
        // The flag is read once, when `compile_source` chooses the hook.
        let saved = UNCACHEABLE_STREAM.with(|c| c.replace(uncacheable));
        let compiled = self.compile_source(src.clone(), &path, false, true);
        UNCACHEABLE_STREAM.with(|c| c.set(saved));
        let mut unit = compiled.and_then(|c| match c {
            CompileOutcome::Ok(u) => Ok(u),
            CompileOutcome::ParseError(e) => Err(Throw::Exception(e)),
            CompileOutcome::Fatal => Err(Throw::Fatal),
        });
        // The opener's stream closes here, with a parse error in flight.
        if crate::object::has_pending_destructors() {
            unit = self.run_due_after(unit);
        }
        let unit = unit?;
        // An include from code on C's ops (a stream wrapper's file:
        // `phar://`, a user wrapper, `php://filter`): the source kept for
        // compiling it to C's ops too (`Vm::zend_include_op_array`).
        if self.include_setup.running {
            self.include_setup.src = Some((unit.clone(), src, path.clone()));
        }
        self.declare_hoisted(&unit)?;
        self.push_include_frame(&unit, FrameKind::Include, dst, Some(kind_name));
        Ok(true)
    }

    /// The "Failed opening" tail of a failed include (the opener already
    /// reported why).
    fn include_failed(
        &mut self,
        kind: IncludeKind,
        kind_name: &str,
        s: &ZStr,
        dst: u32,
    ) -> VmResult<bool> {
        let n = s.to_string_lossy();
        let ip = self
            .ini
            .get("include_path")
            .map(|v| php_runtime::message::text(v).into_owned())
            .unwrap_or_default();
        // `php_message_handler_for_zend`: ZMSG_FAILED_REQUIRE_FOPEN throws.
        if matches!(kind, IncludeKind::Require | IncludeKind::RequireOnce) {
            return Err(self.make_throw(
                "Error",
                &format!("Failed opening required '{n}' (include_path='{ip}')"),
            ));
        }
        self.include_warning(
            kind_name,
            s.as_bytes(),
            &format!("Failed opening '{n}' for inclusion (include_path='{ip}')"),
        )?;
        self.include_result(dst, Value::Bool(false));
        Ok(false)
    }

    /// Runs the source-filter hook (e.g. phar stubs) over script source.
    pub(crate) fn filter_source(&mut self, path: &ZStr, src: Vec<u8>) -> VmResult<Vec<u8>> {
        match self.source_filter {
            Some(f) => f(self, path, src),
            None => Ok(src),
        }
    }

    fn push_include_frame(
        &mut self,
        unit: &Rc<CompiledUnit>,
        kind: FrameKind,
        dst: u32,
        kind_name: Option<&str>,
    ) {
        // An include a function on C's ops makes: its symbol table, `$this`
        // and scopes; its value is the run's (`Vm::execute`).
        if let Some(ex) = self.include_setup.ctx.take() {
            let code = unit.main_code_to_run();
            // On C's ops already: it runs in a frame of theirs
            // (`Vm::zend_include_in_function`), none is made here.
            if code.zend.is_set() {
                self.include_setup.code = Some((code, unit.clone()));
                return;
            }
            let mut f = Frame::new(code, kind);
            // SAFETY: the frame `Vm::zend_include_in_function` is running
            // the include for, which clears the field before it returns.
            unsafe {
                *f.this_mut() = crate::zend_execute::frame_this(ex).cloned();
                *f.scope_mut() = crate::zend_execute::frame_scope(self, ex);
                *f.called_mut() = crate::zend_execute::frame_called(self, ex);
            }
            f.set_ret(RetTarget::Discard);
            *f.builtin_name_mut() = kind_name.map(ZStr::from);
            self.frames.push(f);
            return;
        }
        let mut f = Frame::new(unit.main_code_to_run(), kind);
        let cur = self.frame();
        *f.this_mut() = cur.this().cloned();
        *f.scope_mut() = cur.scope().cloned();
        *f.called_mut() = cur.called().cloned();
        f.set_ret(RetTarget::Tmp(dst));
        *f.builtin_name_mut() = kind_name.map(ZStr::from);
        self.frames.push(f);
    }

    /// The C-ops op array of the file the include just set up (its frame on
    /// top): kept in its unit's code, or compiled from the source the
    /// include read; `None` to run it on the old ops.
    ///
    /// With it, its unit, to be held while it runs: `eval()`'d code's lives
    /// only as long, and the op array points to its static variables.
    fn zend_include_op_array(
        &mut self,
    ) -> Option<(
        *const crate::zend_execute::OpArray,
        Option<Rc<CompiledUnit>>,
    )> {
        let stash = self.include_setup.src.take();
        let kept_parse = self.include_setup.parse.take();
        let f = self.frames.last()?;
        // (`eval()`'d code: `zend_compile_string`'s op array.)
        let eval = f.kind() == FrameKind::Eval;
        if !(eval || f.kind() == FrameKind::Include) {
            return None;
        }
        let code = f.code().clone();
        // Kept with the unit: compiled when this request first ran the
        // file, or when the script cache cached it (a unit the cache holds
        // without them is not compiled again: `zend_compile_file`).
        if let Some(oa) = code.zend.get() {
            return Some((&raw const *oa, stash.map(|(unit, ..)| unit)));
        }
        let (unit, src, path) = stash?;
        if !Rc::ptr_eq(&unit.main.code, &code) {
            return None;
        }
        // The parse the include's own compile kept (an autoload between
        // the two may have compiled another file: only this file's).
        let parsed = kept_parse.filter(|(name, _)| *name == path).map(|(_, p)| p);
        let c = self.zend_compile_file(&src, &path, &unit, false, parsed, eval)?;
        let oa = crate::zend_execute::build_unit_op_array(self, c, &path, Some(&unit))?;
        let _ = code.zend.set(oa);
        code.zend.get().map(|oa| (&raw const *oa, Some(unit)))
    }

    /// Runs `f`, which includes a file while another include is being set up
    /// (from an error handler that one called, say), with a setup of its own:
    /// the other's goes on after it as it was.
    #[cold]
    pub(crate) fn in_new_include_setup<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        let outer = std::mem::take(&mut self.include_setup);
        let r = f(self);
        self.include_setup = outer;
        r
    }

    /// `zend_include_or_eval` from the main script on C's ops: the include
    /// (resolved, compiled, its warnings located at the C-ops op) run on
    /// the old ops from the old main frame below the C-ops frames, the
    /// main script's variables in the global table while it runs; its
    /// value (`true` for an `_once` already included, `false` for a
    /// failure).
    pub(crate) fn zend_include(&mut self, kind: IncludeKind, v: Value) -> VmResult<Value> {
        let Some(main) = self.frames.len().checked_sub(1).filter(|&i| {
            self.frames[i].kind() == FrameKind::Main && !self.frames[i].slots.tmps().is_empty()
        }) else {
            return Err(self.fatal("include on C's ops outside the main script"));
        };
        let saved = std::mem::replace(&mut self.frames[main].slots.tmps_mut()[0], Value::Null);
        // The old main frame does not run: its variables are the C-ops
        // main frame's, so none of its own (an earlier include's, attached
        // back) may be synced over the global table.
        let stale: Vec<Option<Value>> = self.frames[main]
            .slots
            .cvs_mut()
            .iter_mut()
            .map(|c| c.set(None))
            .collect();
        drop(stale);
        let r = (|| {
            let was = std::mem::replace(&mut self.include_setup.running, true);
            let opened = self.op_include(kind, v, 0);
            self.include_setup.running = was;
            if !opened? {
                // Not run (an `_once` already included, a failure): its
                // value is in the result.
                self.include_setup.src = None;
                return Ok(None);
            }
            // The file on C's ops (`ZEND_INCLUDE_OR_EVAL`'s
            // `zend_execute`): its op array compiled once, kept with the
            // unit's code (as opcache keeps a file's op array), run with
            // the global table's variables (`zend_attach_symbol_table`).
            if let Some((oa, _unit)) = self.zend_include_op_array() {
                // The unit's code (which holds the op array) kept while it
                // runs: a file nothing caches lives only as long.
                let code = self.frames.pop().map(|f| f.code().clone());
                // SAFETY: the op array lives in `code`, held until the run
                // is over.
                let oa: &crate::zend_execute::OpArray = unsafe { &*oa };
                let r = crate::zend_execute::run_code(self, oa, true).map(Some);
                drop(code);
                return r;
            }
            // The included code: on the old ops, a call made from C's;
            // its return value is the include's.
            let ex = std::mem::replace(&mut self.current_execute_data, std::ptr::null_mut());
            let base = self.frames.len() - 1;
            self.zend_bridges.push((base, ex));
            let r = self.execute(base);
            self.zend_bridges.pop();
            self.current_execute_data = ex;
            r.map(Some)
        })();
        let v = std::mem::replace(&mut self.frames[main].slots.tmps_mut()[0], saved);
        r.map(|ran| ran.unwrap_or(v))
    }

    /// `zend_include_or_eval` from a function on C's ops (frame `ex`, or an
    /// include run in one): the include runs on the function's symbol
    /// table (`zend_rebuild_symbol_table`: an entry per compiled variable,
    /// in their order, before the file's own), with its `$this`
    /// and scope. The file on C's ops when it compiles whole (a frame
    /// attached to the table, its includer's `$this` and scope); otherwise,
    /// and for `eval()`, on the old ops (its frame's variables the table),
    /// as a call made from C's. Its value (`true` for an `_once` already
    /// included, `false` for a failure).
    ///
    /// # Safety
    /// `ex` is the live frame on C's ops running the include.
    pub(crate) unsafe fn zend_include_in_function(
        &mut self,
        kind: IncludeKind,
        v: Value,
        ex: *mut crate::vm_stack::ExecuteData,
    ) -> VmResult<Value> {
        // SAFETY: the caller's, handed on.
        unsafe {
            match self.quick_include(kind, &v) {
                QuickInclude::No => self.include_in_function_full(kind, Opening::File(v), ex),
                QuickInclude::Included => Ok(Value::Bool(true)),
                QuickInclude::Unit(unit) => {
                    drop(v);
                    match self.declare_alone(&unit, ex) {
                        HandOut::Done => {
                            // (As `Vm::install_persistent_unit` keeps it.)
                            self.units.push(unit);
                            Ok(Value::Int(1))
                        }
                        HandOut::Missing => self.load_alone(kind, &unit, ex),
                        HandOut::No => self.run_quick_unit(kind, unit, ex),
                    }
                }
            }
        }
    }

    /// The include of `unit` from frame `ex` done by declaring its class,
    /// when that is all its code does ([`UnitBrief::alone`]) and the class
    /// is one an earlier request linked, handed out here. Its code then
    /// does not run: it would find the class declared, or declare it, and
    /// return 1.
    ///
    /// # Safety
    /// `ex` is the live frame on C's ops running the include.
    #[inline]
    unsafe fn declare_alone(
        &mut self,
        unit: &CompiledUnit,
        ex: *mut crate::vm_stack::ExecuteData,
    ) -> HandOut {
        let brief = unit.brief();
        let Some(d) = &brief.class else {
            return HandOut::No;
        };
        if !brief.alone.get().unwrap_or_else(|| unit.is_alone())
            || crate::auto_globals::any_compiled()
            // (`zend_set_user_opcode_handler`: one may watch these ops.)
            || !self.user_opcode_handlers.is_empty()
        {
            return HandOut::No;
        }
        // SAFETY: the caller's.
        unsafe {
            // (The include makes the function a symbol table, kept for the
            // next one: memory a program can see taken.)
            if !crate::zend_execute::symbol_table_at_hand(ex) {
                crate::zend_execute::function_symbol_table(ex);
            }
        }
        self.hand_out(d, false)
    }

    /// The include of `unit`, whose code only declares its class
    /// ([`Vm::declare_alone`]), when classes that one was linked with are
    /// missing: the file's frame, which the class loaders see, and the
    /// declaration made in it, without running its two ops.
    ///
    /// # Safety
    /// `ex` is the live frame on C's ops running the include.
    #[inline(never)]
    unsafe fn load_alone(
        &mut self,
        kind: IncludeKind,
        unit: &Rc<CompiledUnit>,
        ex: *mut crate::vm_stack::ExecuteData,
    ) -> VmResult<Value> {
        let (oa, d) = match (unit.op_array(), &unit.brief().class) {
            (Some(oa), Some(d)) if !self.classes.contains_key(&d.lc_name) => (oa, d),
            // SAFETY: the caller's, handed on.
            _ => return unsafe { self.run_quick_unit(kind, unit.clone(), ex) },
        };
        self.units.push(unit.clone());
        // SAFETY: the caller's; the table lives as long as its function's
        // frame, suspended in this op (attached again if need be:
        // `Vm::include_in_function_full`).
        unsafe {
            let t = crate::zend_execute::function_symbol_table(ex);
            let takeovers = crate::zend_execute::symtab_takeovers();
            let r =
                crate::zend_execute::in_code_frame(self, oa, t, |vm| vm.declare_alone_loading(d));
            if crate::zend_execute::symtab_takeovers() != takeovers {
                crate::zend_execute::attach_symbol_table(&mut *t, ex);
            }
            r.map(|()| Value::Int(1))
        }
    }

    /// [`Vm::zend_include_in_function`] of a unit the script cache answered
    /// with, whose code runs.
    ///
    /// # Safety
    /// `ex` is the live frame on C's ops running the include.
    #[inline(never)]
    unsafe fn run_quick_unit(
        &mut self,
        kind: IncludeKind,
        unit: Rc<CompiledUnit>,
        ex: *mut crate::vm_stack::ExecuteData,
    ) -> VmResult<Value> {
        self.install_quick_unit(&unit);
        // (The unit, which holds the op array, is kept while it runs.)
        let Some(oa) = unit.op_array() else {
            // SAFETY: the caller's, handed on.
            return unsafe { self.include_in_function_full(kind, Opening::Unit(unit), ex) };
        };
        // SAFETY: the caller's; the table lives as long as its function's
        // frame, suspended in this op (attached again if need be:
        // `Vm::include_in_function_full`).
        unsafe {
            let t = crate::zend_execute::function_symbol_table(ex);
            let takeovers = crate::zend_execute::symtab_takeovers();
            let was = std::mem::replace(&mut self.include_setup.running, true);
            let declared = self.declare_hoisted(&unit);
            self.include_setup.running = was;
            let r = match declared {
                Ok(()) => {
                    // (What an include that failed may have left.)
                    if self.include_setup.src.is_some() || self.include_setup.parse.is_some() {
                        self.include_setup.src = None;
                        self.include_setup.parse = None;
                    }
                    crate::zend_execute::run_code_in_table(self, oa, t)
                }
                Err(e) => Err(e),
            };
            if crate::zend_execute::symtab_takeovers() != takeovers {
                crate::zend_execute::attach_symbol_table(&mut *t, ex);
            }
            r
        }
    }

    /// [`Vm::zend_include_in_function`] with every case.
    ///
    /// # Safety
    /// `ex` is the live frame on C's ops running the include.
    #[inline(never)]
    unsafe fn include_in_function_full(
        &mut self,
        kind: IncludeKind,
        opening: Opening,
        ex: *mut crate::vm_stack::ExecuteData,
    ) -> VmResult<Value> {
        // SAFETY: the caller's; the table lives as long as its function's
        // frame, suspended in this op.
        unsafe {
            let t = crate::zend_execute::function_symbol_table(ex);
            // (The function's frame stays attached to the table while the
            // file runs: the file's frame takes over the variables they
            // share, and the function's is attached again after it, as
            // `zend_leave_helper` does; a variable new to the table goes
            // after the function's, which keep their places.)
            //
            // Attached again only when some code with compiled variables
            // ran with a table meanwhile (`ZEND_CALL_NEEDS_REATTACH`, which
            // code without any passes on to its includer): a file that only
            // declares, as most a class loader includes, took nothing over,
            // and nor did an `_once` that found the file included.
            let takeovers = crate::zend_execute::symtab_takeovers();
            let mut bridged = false;
            self.include_setup.ctx = Some(ex);
            let r = (|| {
                let was = std::mem::replace(&mut self.include_setup.running, true);
                let opened = match opening {
                    Opening::File(v) => self.op_include_full(kind, &v, 0),
                    Opening::Unit(unit) => self.declare_hoisted(&unit).map(|()| {
                        let name = Some(include_name(kind));
                        self.push_include_frame(&unit, FrameKind::Include, 0, name);
                        true
                    }),
                };
                self.include_setup.running = was;
                self.include_setup.ctx = None;
                // (Not run: an `_once` already included, a failure: its
                // value set aside by `Vm::include_result`.)
                if !opened? {
                    self.include_setup.src = None;
                    return Ok(None);
                }
                // (The code, which holds the op array, kept while it runs, and
                // its unit, as below.)
                if let Some((code, _unit)) = self.include_setup.code.take() {
                    self.include_setup.src = None;
                    self.include_setup.parse = None;
                    if let Some(oa) = code.zend.get() {
                        return crate::zend_execute::run_code_in_table(self, oa, t).map(Some);
                    }
                }
                if let Some((oa, _unit)) = self.zend_include_op_array() {
                    // (The unit's code, which holds the op array, kept while
                    // it runs.)
                    let code = self.frames.pop().map(|f| f.code().clone());
                    let oa: &crate::zend_execute::OpArray = &*oa;
                    let r = crate::zend_execute::run_code_in_table(self, oa, t).map(Some);
                    drop(code);
                    return r;
                }
                bridged = true;
                let ex0 = std::mem::replace(&mut self.current_execute_data, std::ptr::null_mut());
                let base = self.frames.len() - 1;
                self.zend_bridges.push((base, ex0));
                let r = self.execute(base);
                self.zend_bridges.pop();
                self.current_execute_data = ex0;
                r.map(Some)
            })();
            if bridged || crate::zend_execute::symtab_takeovers() != takeovers {
                crate::zend_execute::attach_symbol_table(&mut *t, ex);
            }
            r.map(|ran| {
                ran.unwrap_or_else(|| self.include_setup.value.take().unwrap_or(Value::Bool(true)))
            })
        }
    }

    /// Runs a file as `include` would from builtin code (e.g. the
    /// `auto_prepend_file`, `spl_autoload()`), compiled under its opened
    /// path like an included file.
    pub fn include_file(&mut self, path: &str) -> Result<(), Throw> {
        match self.run_file(path, false) {
            FileRun::Done => Ok(()),
            FileRun::Before(t) => Err(t),
            FileRun::Parse(e) => self.handle_top_throw(Throw::Exception(e)),
            FileRun::Ran(t) => self.handle_top_throw(t),
        }
    }

    /// Compiles and runs the file at `path` for [`Vm::include_file`], or
    /// (`nested`) for [`Vm::execute_script_as_include`]: how far it got.
    fn run_file(&mut self, path: &str, nested: bool) -> FileRun {
        use std::os::unix::ffi::OsStrExt;
        if self.include_setup.running {
            return self.in_new_include_setup(|vm| vm.run_file(path, nested));
        }
        let path = php_runtime::message::bytes(path);
        let path = std::ffi::OsStr::from_bytes(&path);
        let src = match std::fs::read(path) {
            Ok(s) => s,
            Err(_) => return FileRun::Done,
        };
        let p = ZStr::from(
            opened_path(std::path::Path::new(path))
                .as_os_str()
                .as_bytes(),
        );
        let zend_src = src.clone();
        let unit = match self.compile_read_file(Rc::from(src), &p) {
            Ok(CompileOutcome::Ok(u)) => u,
            Ok(CompileOutcome::ParseError(e)) => return FileRun::Parse(e),
            Ok(CompileOutcome::Fatal) => return FileRun::Before(Throw::Fatal),
            Err(t) => return FileRun::Before(t),
        };
        if let Err(t) = self.declare_hoisted(&unit) {
            return FileRun::Before(t);
        }
        let f = Frame::new(unit.main_code_to_run(), FrameKind::Main);
        self.frames.push(f);
        let base = self.frames.len() - 1;
        // On C's ops when the file compiles whole, as the main script.
        {
            let ran = if nested {
                self.try_zend_nested(&zend_src, &p, &unit)
            } else {
                self.try_zend_main(&zend_src, &p, &unit, false)
            };
            if let Some(r) = ran {
                self.frames.truncate(base);
                return match r {
                    Ok(_) => FileRun::Done,
                    Err(t) => FileRun::Ran(t),
                };
            }
        }
        self.observer_begin_top();
        let r = self.execute(base);
        self.frames.truncate(base);
        match r {
            Ok(_) => FileRun::Done,
            Err(t) => FileRun::Ran(t),
        }
    }

    /// [`Vm::try_zend_main`] for a file run while code executes
    /// ([`crate::zend_execute::run_code_nested`]).
    fn try_zend_nested(
        &mut self,
        src: &[u8],
        path: &ZStr,
        unit: &CompiledUnit,
    ) -> Option<VmResult<Value>> {
        if let Some(oa) = unit.main.code.zend.get() {
            // (The unit, the caller's, holds the op array while it runs.)
            return Some(crate::zend_execute::run_code_nested(self, oa));
        }
        let c = self.zend_compile_file(src, path, unit, false, None, false)?;
        let oa = crate::zend_execute::build_unit_op_array(self, c, path, Some(unit))?;
        Some(crate::zend_execute::run_code_nested(self, &oa))
    }

    /// `zend_execute_script(ZEND_INCLUDE, NULL, &file)` as a SAPI calls it
    /// while the request's script runs: `mod_php`'s `php_handler()` for a
    /// sub-request of the request, made by `virtual()` or by the server as
    /// it processes the output the script writes (an SSI `include`). The
    /// file runs as an include of the code executing now
    /// ([`crate::zend_execute::run_code_nested`]), and its end is what
    /// `php_handler()` tells apart ([`ScriptEnd`]):
    ///
    /// * `exit` ends the file only (`zend_exception_error()` clears the
    ///   unwind exit), as does an exception nothing in it caught, which
    ///   goes to the user exception handler, else is reported as the
    ///   "Uncaught" fatal error without a bailout (`E_DONT_BAIL`);
    /// * the bailout of `php_handle_aborted_connection()` (the client is
    ///   gone, `ignore_user_abort` is off), which unwinds as an exit in
    ///   this VM, ends the calling code too;
    /// * a `ParseError` of the file's compile stays pending in the caller
    ///   (no op array: nothing handles it in `zend_execute_script()`);
    /// * a fatal error is a bailout: one raised before any of the file's
    ///   code ran (its compile) leaves the caller able to continue, one
    ///   raised in the running file does not.
    ///
    /// Nothing runs under a throw already pending (`zend_execute()`
    /// returns at once under `EG(exception)`).
    pub fn execute_script_as_include(&mut self, path: &str) -> ScriptEnd {
        if self.pending_throw.is_some() {
            return ScriptEnd::Returned;
        }
        match self.run_file(path, true) {
            FileRun::Done => ScriptEnd::Returned,
            // (An unwind exit left by the compile is cleared the same way.)
            FileRun::Before(Throw::Exit) | FileRun::Ran(Throw::Exit) => Self::exit_end(),
            FileRun::Parse(e) => ScriptEnd::Thrown(Throw::Exception(e)),
            FileRun::Before(Throw::Fatal) => {
                self.survive_bailout();
                ScriptEnd::BailoutBeforeRun
            }
            FileRun::Ran(Throw::Fatal) => ScriptEnd::BailoutRunning,
            // An exception of the compile (a throwing error handler) finds
            // an op array too: `zend_execute()` returns at once and the
            // exception is handled as the file's own.
            FileRun::Before(Throw::Exception(e)) | FileRun::Ran(Throw::Exception(e)) => {
                self.include_uncaught(e)
            }
            FileRun::Before(t @ Throw::FiberSuspend) | FileRun::Ran(t @ Throw::FiberSuspend) => {
                ScriptEnd::Thrown(t)
            }
        }
    }

    /// The tail of `zend_execute_script()` for an exception that escaped
    /// the file, while the caller's code executes:
    /// `zend_user_exception_handler()` — whatever the handler throws is
    /// released (`EG(exception)` after `call_user_function()`), an `exit`
    /// of its too — else `zend_exception_error(EG(exception), E_ERROR)`,
    /// which reports and does not bail out.
    fn include_uncaught(&mut self, e: php_runtime::Obj) -> ScriptEnd {
        if let Some(h) = self.exception_handlers.last().cloned() {
            if !h.is_null() {
                self.exception_handlers.push(Value::Null);
                let r = self.call_user_function(&h, vec![Value::Object(e)]);
                if self.exception_handlers.last().is_some_and(Value::is_null) {
                    self.exception_handlers.pop();
                }
                return match r {
                    Ok(_) | Err(Throw::Exception(_)) => ScriptEnd::Returned,
                    Err(Throw::Exit) => Self::exit_end(),
                    Err(Throw::Fatal) => ScriptEnd::BailoutRunning,
                    Err(t @ Throw::FiberSuspend) => ScriptEnd::Thrown(t),
                };
            }
        }
        // (What the exception's `__toString()` threw stays pending.)
        match self.exception_error(&e, crate::errors::level::ERROR) {
            Some(inner) => ScriptEnd::Thrown(Throw::Exception(inner)),
            None => ScriptEnd::Returned,
        }
    }

    /// How code that ended with [`Throw::Exit`] ended: this VM unwinds
    /// with it for `exit`, which ends the file only, and for the bailout
    /// of `php_handle_aborted_connection()`, which ends the request.
    fn exit_end() -> ScriptEnd {
        if php_sapi::connection::bailed_out() {
            ScriptEnd::Aborted
        } else {
            ScriptEnd::Returned
        }
    }

    /// A bailout the executing code survives (`mod_php`: a fatal error of an
    /// include's compile, `EG(vm_stack_top)` unchanged): the error marked
    /// every object destructed before it bailed out
    /// (`zend_objects_store_mark_destructed()` in `php_error_cb()`), so
    /// the objects alive then never run their destructors, while the ones
    /// made from here on do. For a SAPI that runs code in the request
    /// itself and catches its bailout the same way.
    pub fn survive_bailout(&mut self) {
        use crate::object;
        if object::destructors_enabled() {
            return;
        }
        for o in object::live_objects() {
            let d = object::data(&o);
            d.flags.set(d.flags.get() | object::oflags::DESTRUCTED);
        }
        object::set_destructors_enabled(true);
    }
}

/// How far [`Vm::run_file`] got.
enum FileRun {
    /// The file ran to its end (or could not be read).
    Done,
    /// The compile, or binding what the file declares, failed: none of its
    /// code ran.
    Before(Throw),
    /// The compile raised a `ParseError`.
    Parse(php_runtime::Obj),
    /// The file's code ended with this.
    Ran(Throw),
}

/// How a file run by [`Vm::execute_script_as_include`] ended.
#[derive(Debug)]
pub enum ScriptEnd {
    /// It returned, exited, or its uncaught exception was handled or
    /// reported: the calling code continues.
    Returned,
    /// It left this pending in the calling code (`EG(exception)`).
    Thrown(Throw),
    /// A fatal error before any of its code ran: the calling code
    /// continues.
    BailoutBeforeRun,
    /// A fatal error while it ran: the calling code cannot continue.
    BailoutRunning,
    /// The client is gone and `ignore_user_abort` is off (the bailout of
    /// `php_handle_aborted_connection()`): the calling code cannot
    /// continue either, and ends as that bailout ends it.
    Aborted,
}

/// Whether `name` is an absolute path without empty, `.` or `..`
/// segments and without a trailing slash: such a name needs no resolving
/// to serve as a script cache key (symbolic links aside, which a key may
/// keep, as `accel_make_persistent_key` does).
fn is_normalized_absolute(name: &[u8]) -> bool {
    let n = name.len();
    if n < 2 || name[0] != b'/' || name[n - 1] == b'/' {
        return false;
    }
    // Only a `/` followed by `/` or `.` can start a bad segment: those
    // places are found eight bytes at a time (each byte against the next
    // one), and each is looked at alone. (Splitting into segments cost
    // ~10 instructions a byte, on every include.)
    const SLASH: u64 = u64::from_ne_bytes([b'/'; 8]);
    const DOT: u64 = u64::from_ne_bytes([b'.'; 8]);
    let mut i = 0;
    while i + 9 <= n {
        let (Ok(a), Ok(b)) = (
            <[u8; 8]>::try_from(&name[i..i + 8]),
            <[u8; 8]>::try_from(&name[i + 1..i + 9]),
        ) else {
            break;
        };
        let (here, next) = (u64::from_le_bytes(a), u64::from_le_bytes(b));
        let hits = zero_bytes(here ^ SLASH) & (zero_bytes(next ^ SLASH) | zero_bytes(next ^ DOT));
        if hits == 0 {
            i += 8;
            continue;
        }
        let j = i + (hits.trailing_zeros() / 8) as usize;
        if bad_segment_at(name, j) {
            return false;
        }
        i = j + 1;
    }
    while i + 1 < n {
        if name[i] == b'/' && bad_segment_at(name, i) {
            return false;
        }
        i += 1;
    }
    true
}

/// The high bit of each byte of `v` that is zero, and only those (no
/// borrow from one byte into the next).
#[inline]
fn zero_bytes(v: u64) -> u64 {
    const LOW7: u64 = 0x7f7f_7f7f_7f7f_7f7f;
    !(((v & LOW7) + LOW7) | v | LOW7)
}

/// Whether the segment after the `/` at `i` (not the last byte) is empty,
/// `.` or `..`.
#[inline]
fn bad_segment_at(name: &[u8], i: usize) -> bool {
    match name.get(i + 1..) {
        Some([b'/', ..]) => true,
        Some([b'.'] | [b'.', b'/', ..] | [b'.', b'.'] | [b'.', b'.', b'/', ..]) => true,
        _ => false,
    }
}

/// The `opened_path` of a plain file found at `path` for inclusion: its
/// real path, as `php_resolve_path()` (`tsrm_realpath`) resolves it before
/// `_php_stream_fopen` opens it with `STREAM_ASSUME_REALPATH`, so `..`
/// segments and symbolic links are resolved. If that fails the path is
/// only made absolute (`expand_filepath`).
///
/// With a realpath hook installed (the stream layer's `tsrm_realpath`),
/// resolution goes through `CWDG(realpath_cache)` as in php-src, so a
/// file included again (`include_once` of an autoloaded class, a file in a
/// directory already seen) costs a cache lookup instead of a `readlink`
/// for every path component.
/// `std::fs::read` of `path` into the shared buffer the compiler keeps,
/// without the copy `Rc::from(Vec)` makes: a buffer of the file's size is
/// filled in place. A file that turned out shorter or longer than its size
/// said is read whole the general way.
fn read_shared(path: &std::path::Path) -> std::io::Result<Rc<[u8]>> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let len = file
        .metadata()
        .ok()
        .and_then(|m| usize::try_from(m.len()).ok())
        .unwrap_or(0);
    let mut head = Vec::new();
    if len > 0 {
        use std::os::fd::AsRawFd;
        // Not zeroed first: zeroing a file-sized buffer cost as much as
        // the copy this saves. `read(2)` writes the bytes in place.
        let mut buf = Rc::<[u8]>::new_uninit_slice(len);
        let Some(dst) = Rc::get_mut(&mut buf) else {
            unreachable!("a new Rc is unshared")
        };
        let mut got = 0;
        while got < len {
            let rest = &mut dst[got..];
            // SAFETY: `rest` is a live, exclusively borrowed buffer of
            // `rest.len()` bytes; `read(2)` writes at most that many and
            // never reads them, so uninitialised bytes are fine.
            let k = unsafe { libc::read(file.as_raw_fd(), rest.as_mut_ptr().cast(), rest.len()) };
            match k {
                0 => break,
                k if k > 0 => got += k.unsigned_abs(),
                _ => {
                    let e = std::io::Error::last_os_error();
                    if e.kind() != std::io::ErrorKind::Interrupted {
                        return Err(e);
                    }
                }
            }
        }
        // SAFETY: the first `got` bytes were written by `read(2)`.
        let filled = unsafe { &*(std::ptr::from_ref(&dst[..got]) as *const [u8]) };
        if got < len {
            return Ok(Rc::from(filled));
        }
        // SAFETY: all `len` bytes are written (`got == len`).
        let buf = unsafe { buf.assume_init() };
        let mut more = [0u8; 1];
        if loop {
            match file.read(&mut more) {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                r => break r?,
            }
        } == 0
        {
            return Ok(buf);
        }
        head.reserve(len + 1 + 4096);
        head.extend_from_slice(&buf);
        head.push(more[0]);
    }
    file.read_to_end(&mut head)?;
    Ok(Rc::from(head))
}

/// The script cache dropped a script whose file changed or is gone.
pub fn note_script_discarded() {
    SCRIPT_DISCARDED.with(|d| d.set(true));
}

fn opened_path(path: &std::path::Path) -> std::path::PathBuf {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    if let Some(hook) = REALPATH_HOOK.with(std::cell::Cell::get) {
        if let Some(real) = hook(path.as_os_str().as_bytes()) {
            return std::path::PathBuf::from(std::ffi::OsString::from_vec(real));
        }
        return std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    }
    std::fs::canonicalize(path)
        .or_else(|_| std::path::absolute(path))
        .unwrap_or_else(|_| path.to_path_buf())
}

/// Whether a compiled unit declares functions, closures, classes or
/// attributed constants: only such units stay registered in
/// [`Vm::units`] (Reflection looks closures up there and
/// preloading images them). A unit that declares nothing is released once
/// its code has run and nothing else holds it, like the op array php-src's
/// `zend_include_or_eval` / `zend_eval_stringl` destroys after executing an
/// included file or `eval()`'d string; keeping every such unit made each
/// `eval()` call retain its op array for the rest of the request.
fn include_name(kind: IncludeKind) -> &'static str {
    match kind {
        IncludeKind::Include => "include",
        IncludeKind::IncludeOnce => "include_once",
        IncludeKind::Require => "require",
        IncludeKind::RequireOnce => "require_once",
        IncludeKind::Eval => "eval",
    }
}

/// Runs `f`, whose allocations are a script cache's own (`pemalloc`), not
/// the request's: `memory_get_usage()` does not count them. Not to be
/// nested: what the inner one allocates would be left out twice.
pub fn beyond_request<R>(f: impl FnOnce() -> R) -> R {
    php_memlimit::cached(f)
}

fn declares_anything(unit: &CompiledUnit) -> bool {
    !unit.hoisted_functions.is_empty()
        || !unit.hoisted_classes.is_empty()
        || !unit.decls.functions.borrow().is_empty()
        || !unit.decls.classes.borrow().is_empty()
        || !unit.decls.const_attributes.borrow().is_empty()
}

/// The unit's class declarations (indices of its table) in the order
/// php-src compiles them, which is the order of its class table: a class
/// is added when its declaration has been compiled, so one declared
/// inside a function comes before the classes that follow the function.
/// The unit's table lists the top-level code's declarations first and the
/// nested ones after them: `None` when that is the compile order already
/// (no declaration ends before the one listed before it), else the
/// indices by the line each declaration ends on.
fn compile_order(decls: &[Rc<crate::class::ClassDecl>]) -> Option<Vec<usize>> {
    if decls.windows(2).all(|w| w[0].line_end <= w[1].line_end) {
        return None;
    }
    let mut order: Vec<usize> = (0..decls.len()).collect();
    // A stable sort: declarations ending on one line keep the table's order.
    order.sort_by_key(|&i| decls[i].line_end);
    Some(order)
}

/// A set of indices into a unit's class declarations: a bit mask for the
/// usual few, a vector past 64.
enum DeclSet {
    Mask(u64),
    Wide(Vec<bool>),
}

impl DeclSet {
    /// The indices `0..n` for which `pred` holds.
    fn new(n: usize, mut pred: impl FnMut(usize) -> bool) -> Self {
        if n <= 64 {
            let mut m = 0u64;
            for k in 0..n {
                if pred(k) {
                    m |= 1 << k;
                }
            }
            DeclSet::Mask(m)
        } else {
            DeclSet::Wide((0..n).map(pred).collect())
        }
    }

    fn contains(&self, k: usize) -> bool {
        match self {
            DeclSet::Mask(m) => k < 64 && m & (1 << k) != 0,
            DeclSet::Wide(v) => v.get(k).copied().unwrap_or(false),
        }
    }
}

/// What [`Vm::include_in_function_full`] is to run.
enum Opening {
    /// The file of this name (or, for `eval()`, this code).
    File(Value),
    /// A unit the script cache answered with, installed.
    Unit(Rc<CompiledUnit>),
}

/// What an include of a unit that has run before asks of it, in one place:
/// taken from the unit, its functions and its declaration table, each a few
/// cache lines away, once the unit is whole ([`CompiledUnit::brief`]).
#[derive(Debug)]
#[allow(clippy::struct_excessive_bools)] // facts of the unit, side by side
pub(crate) struct UnitBrief {
    /// The code of `main`.
    code: Rc<crate::opcode::Code>,
    /// The unit's class, when it has a single one, not anonymous, and no
    /// functions to hoist.
    class: Option<Rc<crate::class::ClassDecl>>,
    /// The function table's entries of the functions to hoist, if any.
    functions: Option<Rc<HoistedFunctions>>,
    /// Whether a class is to be declared before the file runs.
    hoisted: bool,
    /// Whether the unit declares anything ([`declares_anything`]).
    declares: bool,
    /// Whether installing the unit has nothing to repeat of its compiling
    /// ([`crate::compiler::UnitMeta`]), the numbers it took left out.
    bare: bool,
    /// Whether the file's own code has static variables.
    statics: bool,
    /// Whether all the file's code does is to declare `class` and to
    /// return 1; not known until the unit with its code on C's ops is
    /// asked ([`CompiledUnit::is_alone`]).
    alone: std::cell::Cell<Option<bool>>,
    /// The op array `code` holds, once asked for
    /// ([`CompiledUnit::op_array`]).
    zend: std::cell::Cell<*const crate::zend_execute::OpArray>,
}

impl CompiledUnit {
    /// What an include asks of the unit. Asked for from the first install
    /// or declaration on: by then the unit is compiled or read back, and
    /// neither its code nor its declarations change any more.
    #[inline]
    pub(crate) fn brief(&self) -> &UnitBrief {
        self.brief.get_or_init(|| {
            let class = match self.decls.classes.borrow().as_slice() {
                [d] if self.hoisted_functions.is_empty()
                    && d.flags & crate::class::cflags::ANON == 0 =>
                {
                    Some(d.clone())
                }
                _ => None,
            };
            UnitBrief {
                code: self.main.code.clone(),
                class,
                functions: (!self.hoisted_functions.is_empty()).then(Rc::default),
                hoisted: !self.hoisted_classes.is_empty(),
                declares: declares_anything(self),
                bare: self.meta.auto_globals.is_empty() && self.meta.halt_offset.is_none(),
                statics: self.main.has_statics(),
                alone: std::cell::Cell::new(None),
                zend: std::cell::Cell::new(std::ptr::null()),
            }
        })
    }

    /// The file's code on C's ops, when it is: without a look at the code
    /// itself, a cache line of its own, but for the first time.
    #[inline]
    fn op_array(&self) -> Option<&crate::zend_execute::OpArray> {
        let brief = self.brief();
        if brief.zend.get().is_null() {
            let oa: &crate::zend_execute::OpArray = brief.code.zend.get()?;
            brief.zend.set(oa);
        }
        // SAFETY: the op array of `brief.code`, which is set once and stays
        // as long as the code, and that as long as the unit.
        Some(unsafe { &*brief.zend.get() })
    }

    /// What including the unit again reads after it, for a script cache to
    /// ask for ahead ([`php_runtime::hint::prefetch`]; the addresses may be
    /// stale by then): the kept link of its one class and the class. `None`
    /// while there may be a link later.
    #[must_use]
    pub fn read_next(&self) -> Option<[*const u8; 3]> {
        match &self.brief().class {
            Some(d) => d.kept.addresses(),
            None => Some([std::ptr::from_ref(self).cast(); 3]),
        }
    }

    /// Finds out [`UnitBrief::alone`].
    #[cold]
    #[inline(never)]
    fn is_alone(&self) -> bool {
        let brief = self.brief();
        // (Asked again while it has no code on C's ops.)
        let (Some(d), Some(oa)) = (&brief.class, brief.code.zend.get()) else {
            return false;
        };
        let alone = brief.bare && !brief.statics && oa.only_declares(d);
        brief.alone.set(Some(alone));
        alone
    }

    /// The main code, for a frame about to run it.
    pub(crate) fn main_code_to_run(&self) -> Rc<crate::opcode::Code> {
        self.main.code.clone()
    }

    /// Makes the unit ready to be included: the static variables of the
    /// file's own code are dropped, as php-src gives every include a new
    /// copy of that code. Those of its functions, methods and property
    /// hooks need no look here: php-src declares them once a request, and
    /// what they hold goes with the request ([`crate::reset::Written`]).
    /// The run-time caches of its op arrays start every request empty by
    /// themselves.
    pub fn clear_runtime_caches(&self) {
        // (By the unit's first lines when it has run before.)
        let code = match self.brief.get() {
            Some(b) if !b.statics => return,
            Some(b) => &b.code,
            None => &self.main.code,
        };
        if code.was_used() {
            code.clear_mark();
            // (A run on C's ops drops its own, `zend_execute::FileStatics`:
            // these are a run's that is still going.)
            if code.has_zend_op_array() {
                return;
            }
            // Dropped with nothing borrowed: a value's destructor may run
            // code that includes the unit.
            let own = self.main.statics.take();
            drop(own);
        }
    }
}

/// [`CompiledUnit::clear_runtime_caches`] of a function: its code, its
/// static variables, its parameters' defaults and attributes and its own.
pub(crate) fn clear_function(f: &crate::func::UserFunction, keep: bool) {
    // Static variables are set only while the function runs (or through
    // `Code::mark_used`): without a run since the last clear they are
    // empty, and borrowing them would write to the function's page.
    if f.code.was_used() {
        f.statics.clear();
    }
    f.code.clear_caches(keep);
    for p in f.params.iter() {
        if let Some(e) = &p.default_expr {
            clear_expr(e, keep);
        }
        clear_attributes(&p.attributes, keep);
    }
    clear_attributes(&f.attributes, keep);
}

/// [`CompiledUnit::clear_runtime_caches`] of a constant expression's code.
fn clear_expr(e: &crate::class::ConstExpr, keep: bool) {
    if let crate::class::ConstExpr::Code(code) = e {
        code.clear_caches(keep);
    }
}

/// [`clear_expr`] of attribute arguments.
fn clear_attributes(attrs: &[crate::class::AttributeInfo], keep: bool) {
    for a in attrs {
        for (_, e) in &a.args {
            clear_expr(e, keep);
        }
    }
}

/// `BUZZS_ZEND_OPS_DUMP`: the ops of a compiled script and of the
/// functions it declares at its top level, one line per op.
/// One line of `BUZZS_ZEND_OPS_LOG` (when it names a file), written whole
/// (parallel processes append to one log).
pub(crate) fn zend_ops_log(line: &str) {
    use std::io::Write as _;
    let Some(log) = std::env::var_os("BUZZS_ZEND_OPS_LOG") else {
        return;
    };
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
    {
        let _ = f.write_all(format!("{line}\n").as_bytes());
    }
}

/// A class's name as the log shows it: the declaration's own spelling,
/// else the lower-case name.
fn full_name_of(lc: &[u8], name: &Option<php_parser::ast::Ident>) -> Vec<u8> {
    name.as_ref()
        .map_or_else(|| lc.to_vec(), |n| n.name.to_vec())
}

fn dump_zend_ops(c: &crate::zend_compile::ZendCompile) {
    if !c.function_name.is_empty() {
        eprintln!("function {}:", c.function_name.to_string_lossy());
    }
    for (i, o) in c.ops.iter().enumerate() {
        eprintln!(
            "{i:4} op{:<3} {}:{:<5} {}:{:<5} {}:{:<5} ext={:#x} L{}",
            o.opcode,
            o.op1_type,
            o.op1,
            o.op2_type,
            o.op2,
            o.result_type,
            o.result,
            o.extended_value,
            o.lineno
        );
    }
    for (_, f) in &c.functions {
        dump_zend_ops(f);
    }
}

#[cfg(test)]
mod tests {
    use super::{is_normalized_absolute, is_uncacheable_stream_path, opened_path};
    use crate::vm::Vm;
    use std::path::{Path, PathBuf};

    /// A `Write` sink shared with the test.
    #[derive(Clone, Default)]
    struct Sink(std::rc::Rc<std::cell::RefCell<Vec<u8>>>);

    impl std::io::Write for Sink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.borrow_mut().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// `get_declared_classes()` lists a file's hoisted classes in the
    /// order the file declares them, also when one waited for a class
    /// declared after it (php-src's class table keeps the place of a
    /// class bound later, see `order_hoisted_classes`). Expected output
    /// from `php8.5 -n` (the CLI without the opcache).
    #[test]
    fn hoisted_classes_keep_the_file_order() {
        let dir = std::env::temp_dir().join(format!("php-vm-hoist-order-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let write = |name: &str, src: &str| std::fs::write(dir.join(name), src).expect("write");
        write("base.php", "<?php\nclass Base {}\nclass Ext {}\n");
        write(
            "decl.php",
            "<?php\nclass Early {}\nclass Later extends Base {}\nclass Child extends Later2 {}\n\
             class Later2 {}\ninterface I {}\nclass Impl implements I {}\n",
        );
        write(
            "decl2.php",
            "<?php\nclass Early2 {}\nclass Later3 extends Base3 {}\nclass Base3 {}\n\
             class Child2 extends Ext {}\n",
        );
        let main = format!(
            "<?php require '{0}/base.php';\n\
             $n = count(get_declared_classes());\n\
             require '{0}/decl.php';\n\
             echo implode(',', array_slice(get_declared_classes(), $n)), \"\\n\";\n\
             $n = count(get_declared_classes());\n\
             require '{0}/decl2.php';\n\
             echo implode(',', array_slice(get_declared_classes(), $n)), \"\\n\";\n",
            dir.display()
        );
        let sink = Sink::default();
        let mut vm = Vm::new(&crate::VmOptions::default(), Box::new(sink.clone()));
        vm.run_script(main.as_bytes(), "main.php");
        drop(vm);
        let _ = std::fs::remove_dir_all(&dir);
        let out = String::from_utf8_lossy(&sink.0.borrow()).into_owned();
        assert_eq!(
            out,
            "Early,Later,Child,Later2,Impl\nEarly2,Later3,Base3,Child2\n"
        );
    }

    /// Every class of a file holds its place in `get_declared_classes()`,
    /// whenever it is bound: a class using a trait above its child, a
    /// class implementing an interface of a file required after it, a
    /// class in a condition, a class declared by a function called later
    /// (in the function's place: php-src adds a class to its table when
    /// the declaration is compiled), an enum, a class with `__toString`.
    /// Expected output from `php8.5 -n`.
    #[test]
    fn every_class_of_a_file_keeps_its_place_in_the_declaration_order() {
        let dir = std::env::temp_dir().join(format!("php-vm-decl-order-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let write = |name: &str, src: &str| std::fs::write(dir.join(name), src).expect("write");
        write("base.php", "<?php\ninterface I {}\nclass Base {}\n");
        write(
            "a.php",
            "<?php\ntrait T3 { public function method() { static $x; echo \"x\\n\"; } }\n\
             class C3 { use T3; }\nclass C4 extends C3 {}\n",
        );
        write(
            "b.php",
            "<?php\nclass P1 {}\nrequire __DIR__ . '/inner.php';\nclass Q1 implements J {}\n\
             class R1 extends P1 {}\n",
        );
        write("inner.php", "<?php\ninterface J {}\nclass InnerA {}\n");
        write(
            "c.php",
            "<?php\nclass First {}\nif (!class_exists('Poly')) { class Poly {} }\n\
             function mk() { class Nested {} }\nclass Second implements I {}\nmk();\n\
             class Third {}\n",
        );
        write(
            "d.php",
            "<?php\nclass D1 implements I {}\nclass D2 extends D3 {}\nclass D3 extends Base {}\n\
             enum E1 { case A; }\n\
             class D4 { public function __toString() { return ''; } }\nclass D5 {}\n",
        );
        let main = format!(
            "<?php require '{0}/base.php';\n\
             foreach (['a', 'b', 'c', 'd'] as $f) {{\n\
               $n = count(get_declared_classes());\n\
               require '{0}/' . $f . '.php';\n\
               echo $f, ': ', implode(',', array_slice(get_declared_classes(), $n)), \"\\n\";\n\
             }}\n",
            dir.display()
        );
        let sink = Sink::default();
        let mut vm = Vm::new(&crate::VmOptions::default(), Box::new(sink.clone()));
        vm.run_script(main.as_bytes(), "main.php");
        drop(vm);
        let _ = std::fs::remove_dir_all(&dir);
        let out = String::from_utf8_lossy(&sink.0.borrow()).into_owned();
        assert_eq!(
            out,
            "a: C3,C4\nb: P1,Q1,R1,InnerA\nc: First,Poly,Nested,Second,Third\n\
             d: D1,D2,D3,E1,D4,D5\n"
        );
    }

    #[test]
    fn only_normalized_absolute_names_are_their_own_cache_key() {
        assert!(is_normalized_absolute(b"/app/vendor/autoload.php"));
        assert!(!is_normalized_absolute(b"/"));
        assert!(!is_normalized_absolute(b"app/a.php"));
        assert!(!is_normalized_absolute(b"/app/vendor/composer/../a.php"));
        assert!(!is_normalized_absolute(b"/app/./a.php"));
        assert!(!is_normalized_absolute(b"/app//a.php"));
        assert!(!is_normalized_absolute(b"/app/dir/"));
        assert!(is_normalized_absolute(b"/app/.env"));
        assert!(is_normalized_absolute(b"/app/..b/...c/a.php"));
        assert!(!is_normalized_absolute(b"/app/b/."));
        assert!(!is_normalized_absolute(b"/app/b/.."));
    }

    /// The word-at-a-time scan agrees with the plain segment rule for each
    /// bad (and harmless) segment at every offset around the eight-byte
    /// steps.
    #[test]
    fn normalized_absolute_scan_matches_the_segment_rule() {
        fn by_segments(name: &[u8]) -> bool {
            name.len() > 1
                && name.first() == Some(&b'/')
                && name.last() != Some(&b'/')
                && name[1..]
                    .split(|&c| c == b'/')
                    .all(|seg| !seg.is_empty() && seg != b"." && seg != b"..")
        }
        for pad in 0..20 {
            for mid in ["", "/", ".", "..", "...", ".x", "x.", "/."] {
                for tail in ["", "/a.php", "/", "/.", "/..", "/.h"] {
                    let name = format!("/{}/{mid}{tail}", "p".repeat(pad));
                    let name2 = format!("/{}{mid}/q{tail}", "p".repeat(pad));
                    for n in [name, name2] {
                        assert_eq!(
                            is_normalized_absolute(n.as_bytes()),
                            by_segments(n.as_bytes()),
                            "{n}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn stream_paths_other_than_file_and_phar_are_not_cacheable() {
        assert!(is_uncacheable_stream_path(
            b"php://filter/read=string.toupper/resource=a.inc"
        ));
        assert!(is_uncacheable_stream_path(b"data://text/plain,x"));
        assert!(!is_uncacheable_stream_path(b"file:///tmp/a.inc"));
        assert!(!is_uncacheable_stream_path(b"phar:///tmp/a.phar/b.php"));
        assert!(!is_uncacheable_stream_path(b"/tmp/a.inc"));
        assert!(!is_uncacheable_stream_path(b"://x"));
        assert!(!is_uncacheable_stream_path(b"data:text/plain,x"));
    }

    fn fake_realpath(path: &[u8]) -> Option<Vec<u8>> {
        path.ends_with(b"found.php")
            .then(|| b"/real/found.php".to_vec())
    }

    // Each test runs on its own thread, so the thread-local hook set here
    // does not leak into other tests.
    #[test]
    fn opened_path_goes_through_the_realpath_hook() {
        assert_eq!(opened_path(Path::new("/")), PathBuf::from("/"));
        Vm::set_include_realpath_hook(fake_realpath);
        assert_eq!(
            opened_path(Path::new("./a/../found.php")),
            PathBuf::from("/real/found.php")
        );
        // An unresolvable path is only made absolute (`expand_filepath`).
        assert_eq!(
            opened_path(Path::new("/nowhere/missing.php")),
            PathBuf::from("/nowhere/missing.php")
        );
    }
}
