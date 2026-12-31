// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Declaration promotion across a startup/request boundary. Only compiled
//! declarations are retained; executor values and linked class caches are not.
//!
//! ref: ext/opcache/ZendAccelerator.c (`accel_preload`, `preload_link`,
//! `preload_remove_declares`)

use crate::class::{cflags, AttributeInfo, ClassDecl, ConstExpr, PropHooks};
use crate::compiler::CompiledUnit;
use crate::few::{Few, One};
use crate::func::{Fun, Func, UserFunction};
use crate::opcode::{Code, DeclTable, OpArray, ParamInfo};
use crate::{Throw, Vm, VmResult};
use php_runtime::Owned;
use php_runtime::ZStr;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

/// What preloading made persistent, as `opcache_get_status()` reports it
/// (`ZCSG(preload_script)` and `ZCSG(saved_scripts)`).
#[derive(Debug, Clone, Default)]
pub struct PreloadInfo {
    /// The preloaded functions, by declared name.
    pub functions: Vec<ZStr>,
    /// The preloaded classes, by declared name.
    pub classes: Vec<ZStr>,
    /// The scripts compiled while preloading (the preload script first).
    pub scripts: Vec<ZStr>,
}

/// How opcache keeps the preload image in its shared segment
/// (`ZCSG(preload_script)`), so that a process or thread that starts after
/// the preload ran takes the declarations from there instead of running the
/// preload script again (`accel_finish_startup`: "Preloading was done in
/// another process"). Registered once by the opcache extension.
#[derive(Clone, Copy, Debug)]
pub struct SharedPreload {
    /// The image another process or thread stored, decoded for this VM's
    /// compile settings; `None` when there is none or it does not fit
    /// them.
    pub load: fn(&mut Vm) -> Option<PersistentDeclarations>,
    /// Stores `declarations` for the others, given the
    /// [`Vm::compile_fingerprint`] of the VM that preloaded them (taken
    /// before [`Vm::finish_preload`] ends its request); whether they are in the
    /// segment afterwards.
    pub publish: fn(Option<u64>, &PersistentDeclarations) -> bool,
}

static SHARED_PRELOAD: std::sync::OnceLock<SharedPreload> = std::sync::OnceLock::new();

/// Keeps the declarations a process preloaded in the shared segment for the
/// processes and threads that start later: whether it did. `fingerprint` is
/// the preloading VM's [`Vm::compile_fingerprint`].
pub fn publish_shared_preload(
    fingerprint: Option<u64>,
    declarations: &PersistentDeclarations,
) -> bool {
    SHARED_PRELOAD
        .get()
        .is_some_and(|hooks| (hooks.publish)(fingerprint, declarations))
}

/// Registers the shared preload store (the first registration stays).
pub fn set_shared_preload(hooks: SharedPreload) {
    let _ = SHARED_PRELOAD.set(hooks);
}

/// The preloaded declarations of the running request, by lowercase name.
struct Preloaded {
    info: Rc<PreloadInfo>,
    functions: HashSet<ZStr>,
    classes: HashSet<ZStr>,
}

thread_local! {
    /// `ZCG(preloading)`: the preload script is running (until the startup
    /// request has shut down and its declarations are linked).
    static PRELOADING: Cell<bool> = const { Cell::new(false) };
    /// The declarations installed from the preload image.
    static PRELOADED: RefCell<Option<Preloaded>> = const { RefCell::new(None) };
    /// While `install_persistent_declarations` runs: the image's classes
    /// not declared yet, by lowercase name.
    static INSTALLING: RefCell<HashMap<ZStr, Rc<ClassDecl>, rustc_hash::FxBuildHasher>> =
        RefCell::new(HashMap::default());
}

/// The name of a class as `%s` prints it: an anonymous class's name ends
/// at its NUL byte.
fn printable_class_name(name: &ZStr) -> String {
    let bytes = name.as_bytes();
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    php_runtime::message::text(&bytes[..end]).into_owned()
}

/// Whether `existing` (a declared class) is the one `decl` declares: the
/// same name, file and line.
fn same_class_declaration(existing: &crate::class::Class, decl: &ClassDecl) -> bool {
    existing.line_start == decl.line_start
        && existing
            .filename
            .as_ref()
            .is_some_and(|f| f.as_bytes() == decl.filename.as_bytes())
}

/// Immutable declaration image produced by a completed preload request.
/// Installation makes an independent graph for every subsequent request.
pub struct PersistentDeclarations {
    pub(crate) functions: Vec<(ZStr, Fun)>,
    /// In the declaration order, which is each file's own order (php-src's
    /// class table order).
    pub(crate) classes: Vec<Rc<ClassDecl>>,
    /// The indices of `classes` in an order that declares each after its
    /// parent, interfaces and traits; empty when `classes` already is one.
    pub(crate) install_order: Vec<u32>,
    pub(crate) aliases: Vec<(ZStr, ZStr)>,
    pub(crate) units: Vec<Rc<CompiledUnit>>,
    pub(crate) halt_offsets: HashMap<ZStr, i64>,
    pub(crate) parsed_sources: HashMap<ZStr, Rc<php_parser::Program>>,
    pub(crate) info: Rc<PreloadInfo>,
}

impl std::fmt::Debug for PersistentDeclarations {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PersistentDeclarations")
            .field("functions", &self.functions.len())
            .field("classes", &self.classes.len())
            .field("aliases", &self.aliases.len())
            .field("units", &self.units.len())
            .finish_non_exhaustive()
    }
}

/// Clone the compiled graph, preserving shared declaration-table identity.
/// Tables are populated after their users so recursive functions cannot
/// recursively clone their own declaration table.
#[derive(Default)]
struct ImageBuilder {
    functions: HashMap<usize, Fun>,
    code: HashMap<usize, crate::func::Handle<Code>>,
    /// A function's parameters, which its op array's `arg_info` shares.
    params: HashMap<usize, Few<ParamInfo>>,
    classes: HashMap<usize, Rc<ClassDecl>>,
    tables: HashMap<usize, crate::func::Handle<DeclTable>>,
    pending: Vec<(
        crate::func::Handle<DeclTable>,
        crate::func::Handle<DeclTable>,
    )>,
}

impl ImageBuilder {
    fn table(
        &mut self,
        original: &crate::func::Handle<DeclTable>,
    ) -> crate::func::Handle<DeclTable> {
        let key = crate::func::Handle::as_ptr(original) as usize;
        if let Some(table) = self.tables.get(&key) {
            return table.clone();
        }
        let table = crate::func::Handle::new(DeclTable::default());
        self.tables.insert(key, table.clone());
        self.pending.push((original.clone(), table.clone()));
        table
    }

    fn expr(&mut self, expr: &ConstExpr) -> ConstExpr {
        match expr {
            ConstExpr::Value(v) => ConstExpr::Value(v.clone()),
            ConstExpr::Native(f) => ConstExpr::Native(*f),
            ConstExpr::Code(code) => {
                let copy = self.code(code);
                // Its op array on C's ops (`Vm::eval_const_expr` runs it),
                // copied with the code, as a function's is.
                if let Some(oa) = code.zend.get() {
                    if !copy.zend.is_set() {
                        let c = self.zend_op_array(oa, std::ptr::null());
                        let _ = copy.zend.set(c);
                    }
                }
                ConstExpr::Code(copy)
            }
        }
    }

    fn attributes(&mut self, attrs: &[AttributeInfo]) -> Vec<AttributeInfo> {
        attrs
            .iter()
            .map(|attr| AttributeInfo {
                name: attr.name.clone(),
                args: attr
                    .args
                    .iter()
                    .map(|(n, e)| (n.clone(), self.expr(e)))
                    .collect(),
                line: attr.line,
                strict: attr.strict,
                source: attr.source.clone(),
                class_cache: crate::class::AttrClassCache::default(),
            })
            .collect()
    }

    fn params(&mut self, original: &Few<ParamInfo>) -> Few<ParamInfo> {
        let key = original.as_ptr() as usize;
        if let Some(params) = self.params.get(&key) {
            return params.clone();
        }
        let params: Few<ParamInfo> = original
            .iter()
            .map(|p| {
                let mut p = p.clone();
                p.default_expr = p.default_expr.as_deref().map(|e| One::new(self.expr(e)));
                p.attributes = self.attributes(&p.attributes).into();
                p
            })
            .collect();
        self.params.insert(key, params.clone());
        params
    }

    fn code(&mut self, original: &crate::func::Handle<Code>) -> crate::func::Handle<Code> {
        let key = crate::func::Handle::as_ptr(original) as usize;
        if let Some(code) = self.code.get(&key) {
            return code.clone();
        }
        let code = crate::opcode::Code::new(OpArray {
            cv_names: original.cv_names.clone(),
            num_statics: original.num_statics,
            static_vars: original.static_vars.clone(),
            filename: original.filename.clone(),
            strict_types: original.strict_types,
            decls: self.table(&original.decls),
            cv_index: std::cell::OnceCell::new(),
        });
        self.code.insert(key, code.clone());
        code
    }

    fn function(&mut self, original: &Fun) -> Fun {
        let key = crate::func::Fun::as_ptr(original) as usize;
        if let Some(function) = self.functions.get(&key) {
            return function.clone();
        }
        let function = Fun::new(UserFunction {
            name: original.name.clone(),
            params: self.params(&original.params),
            required: original.required,
            return_type: original.return_type.clone(),
            flags: original.flags,
            code: self.code(&original.code),
            line_start: original.line_start,
            line_end: original.line_end,
            held_by: std::cell::Cell::default(),
            doc_comment: original.doc_comment.clone(),
            own_statics: crate::func::Statics::default(),
            uses: original.uses.to_vec().into(),
            class_name: original.class_name.clone(),
            attributes: self.attributes(&original.attributes).into(),
            hook_prop: original.hook_prop.clone(),
            call_shape: crate::func::CallShape::default(),
        });
        // Its op array on C's ops, which opcache keeps with the preloaded
        // function, copied with the code (once, when two functions share it).
        // (A trait method's copy: made from the trait's now.)
        if let Some(oa) = original.zend_op_array() {
            if !function.code.zend.is_set() {
                let statics_of = if oa.statics_of.is_null() {
                    std::ptr::null()
                } else {
                    crate::func::Fun::as_ptr(&function)
                };
                let copy = self.zend_op_array(oa, statics_of);
                let _ = function.code.zend.set(copy);
            }
        }
        self.functions.insert(key, function.clone());
        function
    }

    /// A copy of an op array on C's ops for the image: the same ops (their
    /// handlers too) and copies of its literals, its declarations the
    /// image's, its static variables `statics_of`'s, its run-time cache
    /// empty.
    fn zend_op_array(
        &mut self,
        oa: &crate::zend_execute::OpArray,
        statics_of: *const UserFunction,
    ) -> Box<crate::zend_execute::OpArray> {
        Box::new(crate::zend_execute::OpArray {
            ty: oa.ty,
            block: oa.block.duplicate(),
            vars: oa.vars.to_vec().into(),
            last_var: oa.last_var,
            t: oa.t,
            filename: oa.filename.clone(),
            function_name: oa.function_name.clone(),
            num_args: oa.num_args,
            required_num_args: oa.required_num_args,
            cache: crate::run_time_cache::RunTimeCache::kept(
                oa.cache.slots(),
                oa.cache.first_kept(),
            ),
            try_catch: oa.try_catch.to_vec().into(),
            live_range: oa.live_range.to_vec().into(),
            decls: oa.decls.as_ref().map(|t| self.table(t)),
            scope_lc: oa.scope_lc.clone(),
            arg_info: self.params(&oa.arg_info),
            has_type_hints: oa.has_type_hints,
            // (The ops are copied with their handlers.)
            return_type: oa.return_type.clone(),
            closure_data: std::ptr::null(),
            closure_obj: 0,
            lambdas: Cell::new(std::ptr::null()),
            return_mask: oa.return_mask,
            static_variables: oa.static_variables.to_vec().into(),
            ref_args: oa.ref_args,
            statics_of,
            fn_flags: oa.fn_flags,
            strict_types: oa.strict_types,
            returns_ref: oa.returns_ref,
        })
    }

    fn class(&mut self, original: &Rc<ClassDecl>) -> Rc<ClassDecl> {
        let key = Rc::as_ptr(original) as usize;
        if let Some(class) = self.classes.get(&key) {
            return class.clone();
        }
        let mut class = (**original).clone();
        class.attributes = self.attributes(&class.attributes);
        for constant in &mut class.consts {
            constant.value = self.expr(&constant.value);
            constant.attributes = self.attributes(&constant.attributes);
        }
        for property in &mut class.props {
            property.default = property.default.as_ref().map(|e| self.expr(e));
            property.attributes = self.attributes(&property.attributes);
            property.hooks = property.hooks.as_ref().map(|h| {
                Rc::new(PropHooks {
                    get: h.get.as_ref().map(|f| self.function(f)),
                    set: h.set.as_ref().map(|f| self.function(f)),
                    ..(**h).clone()
                })
            });
        }
        for method in &mut class.methods {
            method.func = self.function(&method.func);
        }
        for (_, value, _) in &mut class.cases {
            *value = value.as_ref().map(|e| self.expr(e));
        }
        class.case_attributes = class
            .case_attributes
            .iter()
            .map(|a| self.attributes(a))
            .collect();
        let class = Rc::new(class);
        self.classes.insert(key, class.clone());
        class
    }

    fn unit(&mut self, original: &CompiledUnit) -> Rc<CompiledUnit> {
        Rc::new(CompiledUnit {
            main: self.function(&original.main),
            hoisted_functions: original.hoisted_functions.clone(),
            hoisted_classes: original.hoisted_classes.clone(),
            decls: self.table(&original.decls),
            warnings: original.warnings.clone(),
            anon_end: original.anon_end,
            meta: original.meta.clone(),
            in_script_cache: Cell::new(original.in_script_cache.get()),
            brief: std::cell::OnceCell::new(),
            ct_asked: original.ct_asked.clone(),
            lease: original.lease.clone(),
        })
    }

    fn finish(&mut self) {
        while let Some((original, table)) = self.pending.pop() {
            table.functions.fill(
                original
                    .functions
                    .iter()
                    .map(|f| self.function(f))
                    .collect(),
            );
            table
                .classes
                .fill(original.classes.iter().map(|c| self.class(c)).collect());
            table.const_attributes.fill(
                original
                    .const_attributes
                    .iter()
                    .map(|a| Rc::new(self.attributes(a)))
                    .collect(),
            );
        }
    }
}

impl Vm {
    /// `ZCG(preloading)`: whether the preload script of this thread is
    /// running (`opcache_preloading()`).
    #[must_use]
    pub fn is_preloading() -> bool {
        PRELOADING.with(Cell::get)
    }

    /// Whether the lower-case name `lc` is a function preloading made
    /// persistent for the running request.
    #[must_use]
    pub(crate) fn is_preloaded_name(lc: &[u8]) -> bool {
        PRELOADED.with(|p| {
            p.borrow()
                .as_ref()
                .is_some_and(|p| p.functions.iter().any(|f| f.as_bytes() == lc))
        })
    }

    /// What preloading made persistent for the running request, if the
    /// request was started from a preload image.
    #[must_use]
    pub fn preload_info() -> Option<Rc<PreloadInfo>> {
        PRELOADED.with(|p| p.borrow().as_ref().map(|p| p.info.clone()))
    }

    /// The declarations another process or thread preloaded into the shared
    /// segment, if opcache has such an image for this VM's settings.
    pub fn load_shared_preload(&mut self) -> Option<PersistentDeclarations> {
        (SHARED_PRELOAD.get()?.load)(self)
    }

    /// `accel_preload()`: runs the preload script as the startup request.
    /// [`Self::finish_preload`] then links what it compiled.
    pub fn run_preload(&mut self, src: &[u8], path: &ZStr) -> Result<(), Throw> {
        PRELOADING.with(|p| p.set(true));
        self.run_main(src, path)
    }

    /// Whether `f` is a preloaded function declared again by the
    /// declaration that preloaded it: `preload_remove_declares()` and the
    /// early binding of a preloaded script remove those declarations, so
    /// including a preloaded script again does not redeclare them.
    pub(crate) fn is_preloaded_function(&self, f: &UserFunction) -> bool {
        PRELOADED.with(|p| {
            let p = p.borrow();
            let Some(p) = p.as_ref() else {
                return false;
            };
            let lc = f.name.to_ascii_lowercase();
            p.functions.contains(&lc)
                && matches!(
                    self.functions.get(&lc),
                    Some(Func::User(u)) if u.line_start == f.line_start
                        && u.code.filename.as_bytes() == f.code.filename.as_bytes()
                )
        })
    }

    /// Whether `decl` declares a preloaded class again (see
    /// [`Self::is_preloaded_function`]).
    pub(crate) fn is_preloaded_class(&self, decl: &ClassDecl) -> bool {
        PRELOADED.with(|p| {
            let p = p.borrow();
            let Some(p) = p.as_ref() else {
                return false;
            };
            let lc = decl.name.to_ascii_lowercase();
            p.classes.contains(&lc)
                && self
                    .classes
                    .get(&lc)
                    .is_some_and(|c| same_class_declaration(c, decl))
        })
    }

    /// The first dependency of `decl` that is not declared
    /// (`preload_resolve_deps`): its kind and name.
    fn preload_missing_dependency(&self, decl: &ClassDecl) -> Option<(&'static str, ZStr)> {
        let missing = |n: &ZStr| self.find_class_named(n).is_none();
        if let Some(parent) = decl.parent.as_ref().filter(|&p| missing(p)) {
            return Some(("Unknown parent ", parent.clone()));
        }
        if let Some(interface) = decl.interfaces.iter().find(|&i| missing(i)) {
            return Some(("Unknown interface ", interface.clone()));
        }
        if let Some(t) = decl.traits.iter().find(|&t| missing(t)) {
            return Some(("Unknown trait ", t.clone()));
        }
        None
    }

    /// Links one class while preloading, with its errors suppressed
    /// (`preload_error_cb` and `zend_begin_record_errors`); on failure,
    /// the error (message, file, line) and the class left undeclared.
    fn preload_try_link(&mut self, decl: &Rc<ClassDecl>) -> Result<(), (String, ZStr, u32)> {
        let error_reporting = std::mem::replace(&mut self.error_reporting, 0);
        let last_error = self.last_error.take();
        let exit_status = self.exit_status;
        let destructors = crate::object::destructors_enabled();
        let linked = if decl.flags & cflags::ANON != 0 {
            self.declare_anon_class(decl).map(|_| ())
        } else {
            self.declare_class(decl, false).map(|_| ())
        };
        let error = match linked {
            Ok(()) => None,
            Err(Throw::Exception(e)) => {
                let message = self.exc_prop(&e, "message");
                let file = match self.exc_prop(&e, "file").into_owned() {
                    Owned::Str(f) => f,
                    _ => decl.filename.clone(),
                };
                let line = match self.exc_prop(&e, "line").into_owned() {
                    Owned::Int(l) => u32::try_from(l).unwrap_or(decl.line_start),
                    _ => decl.line_start,
                };
                let message = match message.into_owned() {
                    Owned::Str(m) => m.to_string_lossy(),
                    _ => String::new(),
                };
                Some((message, file, line))
            }
            Err(_) => Some(match self.last_error.take() {
                Some(e) => (
                    php_runtime::message::text(&e.message).into_owned(),
                    e.file,
                    e.line,
                ),
                None => (String::new(), decl.filename.clone(), decl.line_start),
            }),
        };
        self.error_reporting = error_reporting;
        self.last_error = last_error;
        self.exit_status = exit_status;
        crate::object::set_destructors_enabled(destructors);
        match error {
            None => Ok(()),
            Some(error) => {
                // A class registered before a failed check is not declared.
                let lc = decl.name.to_ascii_lowercase();
                let registered = self
                    .classes
                    .get(&lc)
                    .is_some_and(|c| c.decl.as_ref().is_some_and(|d| Rc::ptr_eq(d, decl)));
                if registered {
                    self.classes.remove(&lc);
                    self.class_order.retain(|n| *n != lc);
                    // The class's methods go with it: no pooled frame may
                    // keep one borrowed (`vm::borrows_func`, whose tables
                    // otherwise let a function go only at request reset).
                    self.frames.drop_pool();
                }
                Err(error)
            }
        }
    }

    /// `preload_link()`: declares what the preload script compiled but
    /// did not declare (the top-level declarations of files compiled with
    /// `opcache_compile_file()`, or not reached, and the anonymous classes
    /// whose `new class` did not run), linking classes until no more can
    /// be, then warns about each top-level or anonymous class left
    /// unlinked. Runs after the startup request's shutdown, with its
    /// error handlers and autoloaders gone (no autoloading).
    #[allow(clippy::too_many_lines)]
    fn preload_link(&mut self) {
        self.error_handlers.clear();
        self.autoloaders.clear();
        let units = self.units.clone();
        // Top-level functions are declared when their file is compiled.
        for unit in &units {
            for &i in &unit.hoisted_functions {
                let Some(f) = unit.decls.functions.get(i as usize).cloned() else {
                    continue;
                };
                let lc = f.name.to_ascii_lowercase();
                if !self.functions.contains_key(&lc) {
                    self.functions.insert(lc, Func::User(f));
                    crate::func::bump_func_table_version();
                }
            }
        }
        let mut candidates: Vec<Rc<ClassDecl>> = Vec::new();
        let mut seen: HashSet<usize> = HashSet::new();
        for unit in &units {
            let mut found: Vec<Rc<ClassDecl>> = Vec::new();
            for decl in unit.decls.classes.iter() {
                // `ZEND_ACC_TOP_LEVEL | ZEND_ACC_ANON_CLASS` (preload_link()).
                let wanted = decl.flags & (cflags::ANON | cflags::TOP_LEVEL) != 0;
                if wanted && seen.insert(Rc::as_ptr(decl) as usize) {
                    found.push(decl.clone());
                }
            }
            // The class table holds a file's classes in compile (source)
            // order; the declaration table lists the main op array's first.
            found.sort_by_key(|d| d.line_start);
            candidates.extend(found);
        }
        let is_linked = |vm: &Vm, decl: &Rc<ClassDecl>| {
            if decl.flags & cflags::ANON != 0 {
                return vm.bound_decls.contains_key(&(Rc::as_ptr(decl) as usize));
            }
            vm.classes
                .get(&decl.name.to_ascii_lowercase())
                .is_some_and(|c| c.decl.as_ref().is_some_and(|d| Rc::ptr_eq(d, decl)))
        };
        let mut errors: HashMap<usize, (String, ZStr, u32)> = HashMap::new();
        loop {
            let mut changed = false;
            for decl in &candidates {
                // Anonymous classes too, whether or not the preload script
                // ran their `new class`: their names are their own.
                if is_linked(self, decl) {
                    continue;
                }
                let taken = decl.flags & cflags::ANON == 0
                    && self.classes.contains_key(&decl.name.to_ascii_lowercase());
                if taken || self.preload_missing_dependency(decl).is_some() {
                    continue;
                }
                match self.preload_try_link(decl) {
                    Ok(()) => changed = true,
                    Err(error) => {
                        errors.insert(Rc::as_ptr(decl) as usize, error);
                    }
                }
            }
            if !changed {
                break;
            }
        }
        for decl in &candidates {
            if is_linked(self, decl) {
                continue;
            }
            let anonymous = decl.flags & cflags::ANON != 0;
            let name = printable_class_name(&decl.name);
            let existing = if anonymous {
                None
            } else {
                self.classes.get(&decl.name.to_ascii_lowercase()).cloned()
            };
            let (message, file, line) = if let Some(existing) = existing {
                if same_class_declaration(&existing, decl) {
                    continue;
                }
                (
                    format!("Can't preload already declared class {name}"),
                    decl.filename.clone(),
                    decl.line_start,
                )
            } else if let Some((kind, dep)) = self.preload_missing_dependency(decl) {
                (
                    format!(
                        "Can't preload unlinked class {name}: {kind}{}",
                        dep.to_string_lossy()
                    ),
                    decl.filename.clone(),
                    decl.line_start,
                )
            } else if let Some((message, file, line)) = errors.get(&(Rc::as_ptr(decl) as usize)) {
                (
                    format!("Can't preload unlinked class {name}: {message}"),
                    file.clone(),
                    *line,
                )
            } else {
                continue;
            };
            let _ = self.error_at(crate::errors::level::WARNING, &message, &file, line);
        }
        self.flush_stdout();
    }

    /// The scripts compiled while preloading: the preload script, then the
    /// included and compiled files in order.
    fn preload_scripts(&self) -> Vec<ZStr> {
        let mut scripts = vec![self.script_path.clone()];
        let compiled = self
            .units
            .iter()
            .map(|u| u.main.code.filename.clone())
            .filter(|f| !f.as_bytes().ends_with(b"eval()'d code"));
        for script in self.included.iter().cloned().chain(compiled) {
            if !scripts.iter().any(|s| s.as_bytes() == script.as_bytes()) {
                scripts.push(script);
            }
        }
        scripts
    }

    /// Ends the startup request, after which its VM is of no more use.
    /// Globals, user constants, closures and shutdown callbacks cannot enter
    /// the image. (Not by value: a fiber the script left suspended is unwound
    /// here, and its stack refers to the VM where the script ran.)
    ///
    /// Only a script that failed or exited fails the startup, not what goes
    /// wrong as its request ends (a shutdown function or a destructor that
    /// throws): that one leaves its status in [`Vm::exit_status`].
    ///
    /// # Errors
    /// The script's status, 1 at least, when it failed or exited.
    pub fn finish_preload(
        &mut self,
        result: Result<(), Throw>,
    ) -> Result<PersistentDeclarations, i32> {
        let failed = result.is_err();
        let status = self.shutdown(result);
        if !failed {
            self.preload_link();
        }
        PRELOADING.with(|p| p.set(false));
        // `opcache.opt_debug_level`: the `$PRELOAD$` script and the
        // preloaded files, as `accel_preload()` optimizes them.
        if !failed {
            let level =
                u32::try_from(self.ini.get_long("opcache.optimization_level") & 0xFFFF_FFFF)
                    .unwrap_or(0);
            let debug = self.ini.get_long("opcache.opt_debug_level");
            let out = crate::compiler::optimizer::dump::flush_preload_dumps(level, debug);
            if !out.is_empty() {
                let _ = std::io::Write::write_all(&mut std::io::stderr(), &out);
            }
        }
        // `php_request_shutdown()` leaves per-thread request state behind
        // (a fatal error disables destructors, headers are marked sent with
        // the startup file's output position); the next request starts
        // clean (`zend_activate()`, `sapi_activate()`, `php_output_activate()`).
        crate::object::set_destructors_enabled(true);
        crate::builtins::headers::reset();
        if failed {
            return Err(status.max(1));
        }
        let mut image = ImageBuilder::default();
        let mut functions: Vec<(ZStr, Fun)> = self
            .functions
            .iter()
            .filter_map(|(name, f)| match f {
                Func::User(f) => Some((name.clone(), image.function(f))),
                Func::Builtin(_) => None,
            })
            .collect();
        // (`zend_accel_move_user_functions` takes them off the function table
        // from its end: the last one declared is the first.)
        functions.reverse();
        // The preloaded classes in the declaration order (each file's own
        // order), then as `preload_sort_classes()` leaves the script's
        // class table.
        let mut seen = HashSet::new();
        let mut names: Vec<ZStr> = self
            .class_order
            .iter()
            .filter(|name| {
                self.classes
                    .get(*name)
                    .is_some_and(|c| c.lc_name == **name && c.decl.is_some())
                    && seen.insert((*name).clone())
            })
            .cloned()
            .collect();
        preload_sort_classes(&mut names, |name| self.classes.get(name).cloned());
        let classes: Vec<Rc<ClassDecl>> = names
            .iter()
            .filter_map(|name| {
                self.classes
                    .get(name)?
                    .decl
                    .as_ref()
                    .map(|d| image.class(d))
            })
            .collect();
        // Aliases of user classes, and of internal classes (`class_alias()`
        // of an internal class is preloaded too: GH-18567).
        // In the order `class_alias()` made them, which is where php-src's
        // class table has them: after the classes the script declared.
        let mut aliases: Vec<(ZStr, ZStr)> = Vec::new();
        let mut seen_alias = HashSet::new();
        for name in self.class_order.iter() {
            if let Some(c) = self.classes.get(name) {
                if name.as_bytes() != c.lc_name.as_bytes() && seen_alias.insert(name.clone()) {
                    aliases.push((name.clone(), c.lc_name.clone()));
                }
            }
        }
        let mut others: Vec<(ZStr, ZStr)> = self
            .classes
            .iter()
            .filter(|(name, c)| {
                name.as_bytes() != c.lc_name.as_bytes() && !seen_alias.contains(*name)
            })
            .map(|(name, c)| (name.clone(), c.lc_name.clone()))
            .collect();
        others.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
        // Only the aliases `class_alias()` made are listed as preloaded.
        let made = aliases.len();
        aliases.extend(others);
        let units = self.units.iter().map(|unit| image.unit(unit)).collect();
        image.finish();
        // What extensions compile from PHP source while the VM is
        // constructed is not part of the preload script.
        let scripts = self.preload_scripts();
        let from_script = |file: &ZStr| {
            scripts
                .iter()
                .any(|s| file.as_bytes().starts_with(s.as_bytes()))
        };
        let info = PreloadInfo {
            functions: functions
                .iter()
                .filter(|(_, f)| from_script(&f.code.filename))
                .map(|(_, f)| f.name.clone())
                .collect(),
            // The aliases are listed by their (lowercase) table key, after
            // the classes.
            classes: classes
                .iter()
                .filter(|c| c.flags & cflags::ANON == 0 && from_script(&c.filename))
                .map(|c| c.name.clone())
                .chain(aliases[..made].iter().map(|(alias, _)| alias.clone()))
                .collect(),
            scripts: scripts.clone(),
        };
        let install_order = dependency_order(&classes);
        debug_assert_eq!(
            (php_memlimit::kept_usage(), php_runtime::kept_array_count()),
            (0, 0),
            "what is preloaded outlives the scripts kept"
        );
        let declarations = PersistentDeclarations {
            functions,
            classes,
            install_order,
            aliases,
            units,
            halt_offsets: self.ext.halt_offsets.clone(),
            parsed_sources: self.parsed_sources.borrow().clone(),
            info: Rc::new(info),
        };
        // `php_request_shutdown()` of the startup request: what its script
        // left in static properties, static variables and cycles goes with
        // it, and the first request numbers its objects from 1.
        self.request_reset();
        // (`EG(exit_status)` is the process's, no request start clears it.)
        self.exit_status = status;
        Ok(declarations)
    }

    /// Whether no startup declaration waits to be installed (the usual
    /// state): a class lookup that missed has nothing to install.
    pub(crate) fn installing_is_empty() -> bool {
        INSTALLING.with(|m| m.borrow().is_empty())
    }

    /// Declares the class of the preloaded image named `lc`, when the
    /// image is being installed and has not reached it yet: whether it
    /// did. A class installed before it needs it, e.g. to check a return
    /// type against the parent's, as when preloading linked it; php-src's
    /// preloaded classes are linked already, these are linked again in
    /// each request, where no autoloader is registered yet.
    pub(crate) fn declare_installing(&mut self, lc: &ZStr) -> VmResult<bool> {
        let Some(decl) = INSTALLING.with(|m| m.borrow_mut().remove(lc)) else {
            return Ok(false);
        };
        self.declare_class(&decl, false)?;
        Ok(true)
    }

    /// Installs startup declarations, without executing any startup code,
    /// into a fresh request VM. All function statics and runtime caches are
    /// independent of both the startup executor and other request VMs.
    pub fn install_persistent_declarations(
        &mut self,
        persistent: &PersistentDeclarations,
    ) -> VmResult<()> {
        // (They outlive a restart of the cache, and their links do.)
        let _off = crate::kept_heap::Off::new();
        debug_assert!(!php_memlimit::in_kept());
        let image = installed_image(persistent);
        let functions = image.functions.clone();
        let classes = image.classes.clone();
        let units = image.units.clone();
        // The startup VM was built like this one, so the image also holds
        // what extensions compile from PHP source while the VM is
        // constructed (e.g. `enum RoundingMode`). This VM already declared
        // those; the preload request itself could not have redeclared them.
        for (name, function) in functions {
            if let crate::name_map::Entry::Vacant(e) = self.functions.entry(name) {
                e.insert(Func::User(function));
                crate::func::bump_func_table_version();
            }
        }
        // The startup declaration order has already resolved dependencies.
        // Linking diagnostics were reported by the preload request; opcache
        // installs the linked classes without repeating them.
        let error_reporting = std::mem::replace(&mut self.error_reporting, 0);
        INSTALLING.with(|m| {
            let mut m = m.borrow_mut();
            m.clear();
            for class in &classes {
                if class.flags & cflags::ANON == 0 {
                    m.insert(class.name.to_ascii_lowercase(), class.clone());
                }
            }
        });
        let linked = self.without_declared_observer(|vm| -> VmResult<()> {
            let declare = |vm: &mut Vm, class: &Rc<ClassDecl>| -> VmResult<()> {
                let lc = class.name.to_ascii_lowercase();
                INSTALLING.with(|m| m.borrow_mut().remove(&lc));
                if vm.classes.contains_key(&lc) {
                    return Ok(());
                }
                let anonymous = class.flags & cflags::ANON != 0;
                vm.declare_class(class, anonymous).map(|_| ())
            };
            if persistent.install_order.is_empty() {
                for class in &classes {
                    declare(vm, class)?;
                }
                return Ok(());
            }
            // The image lists a class above one it depends on (`class A
            // extends B {}` above `class B {}` in a file): the classes are
            // declared in dependency order, and the declaration order is
            // put back to the image's.
            let start = vm.class_order.len();
            for &i in &persistent.install_order {
                if let Some(class) = classes.get(i as usize) {
                    declare(vm, class)?;
                }
            }
            let at = start.min(vm.class_order.len());
            let installed = vm.class_order.split_off(at);
            let mut left: HashSet<ZStr> = installed.iter().cloned().collect();
            for class in &classes {
                let lc = class.name.to_ascii_lowercase();
                if left.remove(&lc) {
                    vm.class_order.push(lc);
                }
            }
            for name in installed {
                if left.remove(&name) {
                    vm.class_order.push(name);
                }
            }
            Ok(())
        });
        INSTALLING.with(|m| m.borrow_mut().clear());
        self.error_reporting = error_reporting;
        linked?;
        for (alias, name) in &persistent.aliases {
            if let Some(class) = self.classes.get(name).cloned() {
                if self.classes.get(alias).is_none() {
                    if class.flags & crate::class::cflags::INTERNAL != 0 {
                        self.internal_class_gen += 1;
                    }
                    self.classes.insert(alias.clone(), class);
                    // Listed by `get_declared_classes()` under its key,
                    // after the preloaded classes (as php-src's table).
                    self.class_order.push(alias.clone());
                }
            }
        }
        self.units.extend(units);
        self.ext
            .halt_offsets
            .extend(persistent.halt_offsets.clone());
        self.parsed_sources
            .borrow_mut()
            .extend(persistent.parsed_sources.clone());
        let lower = |names: &[ZStr]| -> HashSet<ZStr> {
            names.iter().map(ZStr::to_ascii_lowercase).collect()
        };
        let preloaded = Preloaded {
            functions: lower(&persistent.info.functions),
            classes: lower(&persistent.info.classes),
            info: persistent.info.clone(),
        };
        PRELOADED.with(|p| *p.borrow_mut() = Some(preloaded));
        self.record_preload_base(persistent);
        Ok(())
    }
}

/// The declarations [`Vm::install_persistent_declarations`] installs: a
/// copy of the startup image, made once per thread and handed to every
/// request of it afterwards (as opcache's shared preloaded code), its run-
/// time caches and function statics emptied first, as a cached script's
/// are. Holding the class declarations keeps their links
/// (`classlink`) for the next request, so the classes are not linked again.
struct InstalledImage {
    functions: Vec<(ZStr, Fun)>,
    classes: Vec<Rc<ClassDecl>>,
    units: Vec<Rc<CompiledUnit>>,
}

thread_local! {
    /// This thread's [`InstalledImage`], with the identity of the
    /// declarations it was made from (their `info`, held so that it is not
    /// freed and its address reused by other declarations).
    static INSTALLED_IMAGE: RefCell<Option<(Rc<PreloadInfo>, Rc<InstalledImage>)>> =
        const { RefCell::new(None) };
}

/// The strings of this thread's [`InstalledImage`] that lie in `range`.
#[cfg(debug_assertions)]
#[must_use]
pub fn installed_strings_within(range: std::ops::Range<usize>) -> Vec<String> {
    let Some((info, image)) = INSTALLED_IMAGE.with(|i| i.borrow().clone()) else {
        return Vec::new();
    };
    let all = PersistentDeclarations {
        functions: image.functions.clone(),
        classes: image.classes.clone(),
        install_order: Vec::new(),
        aliases: Vec::new(),
        units: image.units.clone(),
        halt_offsets: HashMap::new(),
        parsed_sources: HashMap::new(),
        info,
    };
    php_memlimit::persistent(|| crate::bytecode_cache::strings_within(&all, range))
}

fn installed_image(persistent: &PersistentDeclarations) -> Rc<InstalledImage> {
    let cached = INSTALLED_IMAGE.with(|i| {
        i.borrow()
            .as_ref()
            .filter(|(info, _)| Rc::ptr_eq(info, &persistent.info))
            .map(|(_, image)| image.clone())
    });
    if let Some(image) = cached {
        for unit in &image.units {
            unit.clear_runtime_caches();
        }
        for (_, f) in &image.functions {
            crate::include::clear_function(f, false);
        }
        return image;
    }
    let mut builder = ImageBuilder::default();
    let functions: Vec<_> = persistent
        .functions
        .iter()
        .map(|(name, f)| (name.clone(), builder.function(f)))
        .collect();
    let classes: Vec<_> = persistent
        .classes
        .iter()
        .map(|c| builder.class(c))
        .collect();
    let units: Vec<_> = persistent.units.iter().map(|u| builder.unit(u)).collect();
    builder.finish();
    let image = Rc::new(InstalledImage {
        functions,
        classes,
        units,
    });
    INSTALLED_IMAGE.with(|i| *i.borrow_mut() = Some((persistent.info.clone(), image.clone())));
    image
}

/// `preload_sort_classes()` (ext/opcache/ZendAccelerator.c), which
/// `accel_preload()` runs over the preload script's class table: a class
/// whose parent, or one of whose interfaces, is a user class listed after
/// it changes places with that class, and is looked at again in its new
/// place. (An exchange, not a move: `Early, Later extends Base, Mid
/// implements I, I, Base` becomes `Early, Base, I, Mid, Later`.) Traits
/// are not looked at. `names` are the lowercase names in table order.
fn preload_sort_classes(
    names: &mut [ZStr],
    class: impl Fn(&ZStr) -> Option<Rc<crate::class::Class>>,
) {
    let user = |c: &crate::class::Class| c.flags & cflags::INTERNAL == 0;
    let mut i = 0;
    while i < names.len() {
        let Some(c) = class(&names[i]) else {
            i += 1;
            continue;
        };
        let later = |names: &[ZStr], lc: &ZStr| {
            names
                .get(i + 1..)
                .and_then(|rest| rest.iter().position(|n| n == lc))
                .map(|j| i + 1 + j)
        };
        let dependency = c
            .parent
            .iter()
            .chain(&c.interfaces)
            .filter(|p| user(p))
            .find_map(|p| later(names, &p.lc_name));
        match dependency {
            // `goto try_again`: the class now at `i` is looked at next.
            Some(j) => names.swap(i, j),
            None => i += 1,
        }
    }
}

/// An order of `classes` (their indices) in which each comes after the
/// classes of the image it extends, implements or uses; empty when the
/// image's own order is one. The image lists classes in their files'
/// order (php-src's class table order: `zend_compile_class_decl()` adds a
/// class when it is compiled, whenever it is bound), where a class may
/// stand above its parent; php-src's preloaded classes are linked already
/// and need no order, these are declared again in each request.
fn dependency_order(classes: &[Rc<ClassDecl>]) -> Vec<u32> {
    fn key(name: &ZStr) -> Vec<u8> {
        let b = name.as_bytes();
        b.strip_prefix(b"\\").unwrap_or(b).to_ascii_lowercase()
    }
    /// Places class `i` after the classes it depends on. `state`: 0 not
    /// reached, 1 being placed (a cycle, which linking refused: left
    /// where it is met), 2 placed.
    fn place(
        i: usize,
        classes: &[Rc<ClassDecl>],
        index: &HashMap<Vec<u8>, usize>,
        state: &mut [u8],
        order: &mut Vec<u32>,
    ) {
        if state[i] != 0 {
            return;
        }
        state[i] = 1;
        let d = &classes[i];
        for dep in d.parent.iter().chain(&d.interfaces).chain(&d.traits) {
            if let Some(&j) = index.get(&key(dep)) {
                place(j, classes, index, state, order);
            }
        }
        state[i] = 2;
        #[allow(clippy::cast_possible_truncation)] // an image holds fewer classes than 2^32
        order.push(i as u32);
    }
    let index: HashMap<Vec<u8>, usize> = classes
        .iter()
        .enumerate()
        .map(|(i, c)| (key(&c.name), i))
        .collect();
    let mut state = vec![0u8; classes.len()];
    let mut order = Vec::with_capacity(classes.len());
    for i in 0..classes.len() {
        place(i, classes, &index, &mut state, &mut order);
    }
    if order.iter().enumerate().all(|(k, &i)| k == i as usize) {
        return Vec::new();
    }
    order
}
