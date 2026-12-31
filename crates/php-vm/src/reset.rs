// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Request reset restoring clean VM state across request boundaries
//! without rebuilding the VM (for persistent worker SAPIs such as `mod_php`).

use crate::class::{cflags, Class, ClassConst, ClassUpdate, ConstExpr, StaticProp, StaticState};
use crate::func::{Fun, Func};
use crate::vm::{Throw, Vm};
use php_runtime::array::DeepRelease;
use php_runtime::{Value, ZStr};
use std::cell::RefCell;
use std::rc::Rc;

thread_local! {
    /// The function table the last full pass of [`Vm::request_reset`] on
    /// this thread left: its VM (by the VM's own `empty_code`, which the
    /// `Weak` keeps from being reused by another VM) and its length.
    static CLEAN_FUNCTIONS: RefCell<Option<(crate::func::WeakHandle<crate::opcode::Code>, usize)>> =
        const { RefCell::new(None) };
    /// The same for the class table: what the last full pass left.
    static CLEAN_CLASSES: RefCell<Option<(crate::func::WeakHandle<crate::opcode::Code>, usize, usize)>> =
        const { RefCell::new(None) };
}

/// The objects store and the collector as the next request's VM must find
/// them, once a request's VM was dropped on this thread and another request
/// follows on it (`php --repeat`, `php -l` with more files): what the
/// dropped VM's request leaked to cycles is freed, and the next request's
/// objects are numbered from 1 again. php-src gives each request a fresh
/// objects store (`zend_objects_store_init()` from `init_executor()`) and
/// collector (`gc_reset()`); here both are per thread and outlive a VM, so
/// without this the next request reuses the handles the drop freed, in the
/// order it freed them (`var_dump()`'s `#n`, `spl_object_id()`).
pub fn release_dropped_vm_objects() {
    crate::object::free_object_storage();
    crate::gc::request_startup(crate::gc::enabled());
    crate::object::reset_store();
}

/// A static property's storage slot and what is known of it.
type StaticSlot = (Rc<RefCell<Value>>, Rc<StaticState>);

/// What the request under way wrote into its functions and classes and its
/// end drops: the static variables of the functions that bound one, the
/// static properties that were fetched, the constants that were evaluated
/// and the classes whose property defaults were.
///
/// Each write site lists what it wrote (once, or again for a value set
/// again), so the end of a request goes through these lists and nothing
/// else. It used to look at every constant of every internal class (some
/// 2,700, each a cold cache line) and at every static property, constant
/// and method of every declared class to find the few that were written.
///
/// The lists hold what they name, all of which stays declared until the
/// request ends anyway, and keep their room for the next request; the room
/// is no request's memory (`memory_get_usage()`).
#[derive(Debug, Default)]
pub(crate) struct Written {
    functions: RefCell<Vec<Fun>>,
    statics: RefCell<Vec<StaticSlot>>,
    consts: RefCell<Vec<Rc<ClassConst>>>,
    classes: RefCell<Vec<Rc<Class>>>,
    /// The internal classes with static properties (few have any), and the
    /// class table's length and the generation of the internal classes
    /// (`Vm::internal_class_gen`) they were collected at.
    with_statics: Vec<Rc<Class>>,
    collected_at: Option<(usize, u64)>,
}

impl Written {
    fn add<T>(list: &RefCell<Vec<T>>, entry: T) {
        let mut list = list.borrow_mut();
        let len = list.len();
        if len == list.capacity() {
            php_memlimit::persistent(|| list.reserve(len.max(32)));
        }
        list.push(entry);
    }

    /// Goes through `list` from its last entry back (as
    /// `zend_shutdown_executor_values()` goes through the tables) and
    /// empties it.
    fn take_each<T>(list: &RefCell<Vec<T>>, mut each: impl FnMut(&T)) {
        // (Not borrowed while a value is dropped.)
        let mut entries = list.take();
        for entry in entries.drain(..).rev() {
            each(&entry);
        }
        *list.borrow_mut() = entries;
    }

    /// `f` was given a static variable to hold (`UserFunction::mark_used` says once
    /// a request).
    pub(crate) fn note_function(&self, f: Fun) {
        Self::add(&self.functions, f);
    }

    /// The storage slot of `sp` is handed out in request `request`, to be
    /// written perhaps.
    #[inline]
    pub(crate) fn note_static(&self, sp: &StaticProp, request: u64) {
        if sp.initialized.list(request) {
            Self::add(&self.statics, (sp.cell.clone(), sp.initialized.clone()));
        }
    }

    /// `k` was evaluated.
    pub(crate) fn note_const(&self, k: &Rc<ClassConst>) {
        Self::add(&self.consts, k.clone());
    }

    /// The property defaults of `c` were evaluated for this request, or a
    /// first entry was put in its case map.
    pub(crate) fn note_class(&self, c: &Rc<Class>) {
        Self::add(&self.classes, c.clone());
    }

    /// Drops the static variables of the request's functions, methods and
    /// property hooks.
    fn clear_functions(&self) {
        let mut old = DeepRelease::new();
        Self::take_each(&self.functions, |f| {
            f.clear_mark();
            let held = f.statics().take();
            for r in held.into_iter().flatten() {
                old.push(Value::Reference(r));
            }
        });
        old.finish();
    }

    /// Drops the static properties, constants, property defaults and enum
    /// cases of the request's classes. `Closure`'s first-class-callable
    /// cache (`f(...)`, see `closure.rs`) lives in its enum cases: its
    /// closures are the request's objects, and a function of the next
    /// request may have the same name.
    fn clear_classes(&self) {
        let mut old = DeepRelease::new();
        // (As linking leaves them: a class kept for the next request needs
        // nothing put back for them, `LinkedEntry::refresh`.)
        Self::take_each(&self.statics, |(cell, state)| {
            // (None: a site that kept the cell sees that by it.)
            old.push(cell.replace(Value::UNDEF));
            state.set(false);
        });
        old.finish();
        // (A constant or default evaluated while its class was linked is
        // the class's fresh state since: it is kept, see `ResetCell`.)
        Self::take_each(&self.consts, |k| k.value.clear_with(|| None));
        Self::take_each(&self.classes, |c| {
            let Some(x) = c.extra() else { return };
            if !c.defaults_last() {
                if x.defaults.borrow().is_some() {
                    ClassUpdate::keep(c);
                }
                x.defaults.clear_with(|| None);
                c.clear_defaults_raw();
            }
            x.enum_cases.clear_with(Default::default);
        });
    }
}

/// A VM dropped without a reset (a host that makes one for each request):
/// the functions of a kept script hold nothing of its request either.
impl Drop for Written {
    fn drop(&mut self) {
        self.clear_functions();
    }
}

/// Post-preload table watermarks recorded by
/// [`Vm::install_persistent_declarations`] so [`Vm::request_reset`] preserves
/// preloaded functions, classes, aliases, units, bound declarations, halt
/// offsets, and parsed sources without re-installing them on every request.
#[derive(Debug, Default)]
pub(crate) struct PreloadBase {
    pub(crate) functions_len: usize,
    pub(crate) classes_len: usize,
    pub(crate) class_order_len: usize,
    pub(crate) units_len: usize,
    pub(crate) bound_decls: Vec<(usize, Rc<Class>)>,
    pub(crate) halt_offsets: Vec<(ZStr, i64)>,
    pub(crate) parsed_sources: Vec<(ZStr, Rc<php_parser::Program>)>,
}

/// The static properties of an internal class go back to their initial
/// values at the end of a request.
fn reset_static_props(c: &Class) {
    for p in &c.static_props {
        if let Some(ConstExpr::Value(init)) = &p.default {
            *p.cell.borrow_mut() = init.clone();
        } else {
            *p.cell.borrow_mut() = p.without_default();
        }
        if !p.initialized.get() {
            p.initialized.set(true);
        }
    }
}

impl Vm {
    /// Whether the class table holds no user class and no alias: it has
    /// the length the last full pass of [`Vm::request_reset`] left this
    /// VM's table with. A request only adds classes (a declaration, an
    /// alias), so an equal length means none was added.
    fn classes_clean(&self) -> bool {
        CLEAN_CLASSES.with(|c| {
            c.borrow().as_ref().is_some_and(|(vm, len, _)| {
                std::ptr::eq(vm.as_ptr(), crate::func::Handle::as_ptr(&self.empty_code))
                    && *len == self.classes.len()
            })
        })
    }

    /// The class table's and the declaration order's lengths the last
    /// full pass of [`Vm::request_reset`] left this VM with.
    fn clean_class_lens(&self) -> Option<(usize, usize)> {
        CLEAN_CLASSES.with(|c| {
            c.borrow().as_ref().and_then(|(vm, len, order)| {
                std::ptr::eq(vm.as_ptr(), crate::func::Handle::as_ptr(&self.empty_code))
                    .then_some((*len, *order))
            })
        })
    }

    /// The length the last pass of [`Vm::request_reset`] left this VM's
    /// function table with, all of it internal functions (see there).
    fn clean_functions_len(&self) -> Option<usize> {
        CLEAN_FUNCTIONS.with(|c| {
            c.borrow().as_ref().and_then(|(vm, len)| {
                std::ptr::eq(vm.as_ptr(), crate::func::Handle::as_ptr(&self.empty_code))
                    .then_some(*len)
            })
        })
    }

    /// `zend_deactivate()` after `shutdown_executor()`, for a SAPI that
    /// drops the VM once the request is over (CGI, FPM):
    /// `zend_ini_deactivate()` restores every directive the request
    /// modified, in the order they were first modified, through the
    /// entry's handlers at the deactivate stage. Their diagnostics (a
    /// `max_memory_limit` below what the request still holds,
    /// `zlib.output_compression` against an `output_handler` not yet
    /// restored) are reported as C reports them: "in Unknown on line 0",
    /// from "PHP Request Shutdown", and with no fatal error backtrace
    /// (GHSA-2fjv-p558-g82m). Each handler runs in its own `zend_try`: one
    /// that bails out does not stop the others.
    pub fn ini_deactivate(&mut self) {
        self.in_shutdown = true;
        self.executor_active = false;
        for name in self.ini.modified_names() {
            self.deactivate_ini_directive(&name);
        }
    }

    /// `zend_ini_deactivate()` for one directive (see
    /// [`Vm::ini_deactivate`]).
    fn deactivate_ini_directive(&mut self, name: &str) {
        use php_support::ini::Stage;
        let memory = name == "memory_limit" || name == "max_memory_limit";
        if memory {
            let usage = self.end_usage.max(php_memlimit::real_usage());
            self.ini.memory_usage = u64::try_from(usage).unwrap_or(u64::MAX);
        }
        let mut sink: Vec<php_support::Diagnostic> = Vec::new();
        self.ini.restore(name, Stage::Deactivate, &mut sink);
        for d in sink {
            let level = i64::from(d.level.0);
            let _ = if d.docref {
                self.docref(level, &d.message)
            } else {
                self.error(level, &d.message)
            };
        }
        // The limit itself is left alone: the request's allocations
        // may still exceed the restored value ("set the memory limit
        // when the memory manager has been shut down").
        if !memory {
            self.sync_ini(name);
        }
        if let Some(h) = self.ini_modify_hooks.get(name).copied() {
            let v = self.ini.get(name).map(<[u8]>::to_vec).unwrap_or_default();
            self.ini_stage = crate::ext::IniStage::Deactivate;
            let _ = h(self, &v);
            self.ini_stage = crate::ext::IniStage::Runtime;
        }
    }

    /// Worker mode: the directives modified so far with their current
    /// values, taken when a request starts so that
    /// [`Vm::worker_ini_restore`] can put back what the request changed
    /// and leave what the worker script set before it.
    #[must_use]
    pub fn worker_ini_snapshot(&self) -> Vec<(String, Vec<u8>)> {
        self.ini
            .modified_names()
            .into_iter()
            .map(|n| {
                let v = self.ini.get(&n).map(<[u8]>::to_vec).unwrap_or_default();
                (n, v)
            })
            .collect()
    }

    /// Worker mode: the end of a request puts every directive back to what
    /// `snapshot` ([`Vm::worker_ini_snapshot`]) recorded. One the request
    /// was first to modify is restored as `zend_ini_deactivate()` restores
    /// it; one the worker had modified, whose value the request changed or
    /// `ini_restore()`d, is set to the worker's value again.
    pub fn worker_ini_restore(&mut self, snapshot: &[(String, Vec<u8>)]) {
        for name in self.ini.modified_names() {
            if !snapshot.iter().any(|(n, _)| *n == name) {
                self.deactivate_ini_directive(&name);
            }
        }
        for (name, value) in snapshot {
            if self.ini.get(name) == Some(value.as_slice()) {
                continue;
            }
            let _ = self.call_function(
                "ini_set",
                vec![
                    Value::string(name.as_str()),
                    Value::string(value.as_slice()),
                ],
            );
        }
    }

    /// Records the post-preload table lengths and side tables so subsequent
    /// [`Vm::request_reset`] calls keep preloaded declarations intact.
    pub(crate) fn record_preload_base(
        &mut self,
        persistent: &crate::persistence::PersistentDeclarations,
    ) {
        self.preloaded_base = PreloadBase {
            functions_len: self.functions.len(),
            classes_len: self.classes.len(),
            class_order_len: self.class_order.len(),
            units_len: self.units.len(),
            bound_decls: self
                .bound_decls
                .iter()
                .map(|(&k, c)| (k, c.clone()))
                .collect(),
            halt_offsets: persistent
                .halt_offsets
                .iter()
                .map(|(k, &v)| (k.clone(), v))
                .collect(),
            parsed_sources: persistent
                .parsed_sources
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        };
        let fn_stamp = (
            crate::func::Handle::downgrade(&self.empty_code),
            self.functions.len(),
        );
        CLEAN_FUNCTIONS.with(|c| *c.borrow_mut() = Some(fn_stamp));
        let cls_stamp = (
            crate::func::Handle::downgrade(&self.empty_code),
            self.classes.len(),
            self.class_order.len(),
        );
        CLEAN_CLASSES.with(|c| *c.borrow_mut() = Some(cls_stamp));
    }

    /// Worker mode: runs the extensions' hooks for `phase`.
    pub fn worker_run_hooks(&mut self, phase: crate::ext::WorkerPhase) {
        for i in 0..self.worker_hooks.len() {
            let hook = self.worker_hooks[i];
            hook(self, phase);
        }
    }

    /// Worker mode: runs the shutdown functions registered since the
    /// request started (`register_shutdown_function()` after the first
    /// `base` of them, which the worker script registered) in registration
    /// order, as `php_request_shutdown()` runs them for a request, and
    /// forgets them. The worker's own frames stay; an uncaught exception
    /// is reported and ends the run, as does `exit`.
    pub fn worker_run_shutdown_functions(&mut self, base: usize) {
        let mut i = base;
        while i < self.shutdown_functions.len() {
            let (cb, args) = self.shutdown_functions[i].clone();
            i += 1;
            let r = match self.resolve_callable_for_call(&cb) {
                Ok(mut call) => {
                    call.dynamic = true;
                    call.args = args.into_iter().collect();
                    self.call_pending(call)
                }
                Err(e) => Err(e),
            };
            match r {
                Ok(_) => {}
                Err(Throw::Exception(e)) => {
                    if self.uncaught_exception(e).is_err() {
                        break;
                    }
                }
                Err(Throw::Exit | Throw::Fatal | Throw::FiberSuspend) => break,
            }
        }
        self.shutdown_functions.truncate(base);
    }

    /// Worker mode (an application server's script that keeps running and
    /// handles one request after another, as `FrankenPHP`'s
    /// `frankenphp_worker_request_startup()`): what the next request handled
    /// inside the running script starts afresh. The headers and response
    /// code, the output layer and `error_get_last()`; the script's
    /// functions, classes, objects, globals and INI values stay, as the
    /// script is one long PHP request. The SAPI repopulates the
    /// superglobals for the new request.
    pub fn worker_request_reset(&mut self) {
        self.headers_sent = false;
        self.response_mimetype = None;
        self.send_default_content_type = true;
        crate::builtins::headers::reset();
        php_sapi::connection::request_startup();
        self.output.reset();
        self.output_handler_threw = false;
        self.last_error = None;
        self.error_msg_html_ready = false;
    }

    /// `sapi_send_headers()`: sends the response headers unless they went
    /// out with the first output (a SAPI ending a worker-mode request,
    /// which has no request shutdown to do it). `false` when output is
    /// refused (a HEAD request).
    pub fn send_headers(&mut self) -> bool {
        crate::builtins::headers::send_headers(self)
    }

    /// `clean_non_persistent_constants()`: the constants the request defined
    /// leave the table, without a new version of the internal ones (what the
    /// compiler knows of those stays valid across requests).
    pub(crate) fn clean_user_constants(&mut self) {
        let had_attributes = !self.const_attributes.is_empty();
        for name in &self.user_constants {
            self.constants.inner_mut_unversioned().remove(name);
            self.const_attributes.remove(name);
            self.const_files.remove(name);
            self.const_names.remove(name);
        }
        self.user_constants.clear();
        if had_attributes {
            *self.const_deprecation_filter.borrow_mut() = ((u64::MAX, usize::MAX), Vec::new());
        }
    }

    /// Whether the table has an internal class under `name`.
    fn is_internal_class(&self, name: &ZStr) -> bool {
        self.classes
            .get(name)
            .is_some_and(|c| c.flags & cflags::INTERNAL != 0)
    }

    /// Restores clean start-of-request state on a persistent VM instance:
    /// drops user functions, classes and constants, resets superglobals,
    /// statics, autoloaders, error handlers, output buffers, headers, INI,
    /// handle counter and extension state.
    #[allow(clippy::too_many_lines)] // php_request_shutdown()'s steps, in order
    pub fn request_reset(&mut self) {
        // The extensions' request shutdown (`RSHUTDOWN`) runs once per
        // request, as `php_request_shutdown()` runs it: when `Vm::shutdown`
        // ran (it sets `request_ending` first and always reaches its
        // `run_shutdown_hooks()` and what follows it), the hooks are not run
        // a second time.
        if !self.in_shutdown && !self.request_ending {
            self.in_shutdown = true;
            self.run_shutdown_hooks();
            self.close_resources();
            self.run_post_deactivate_hooks();
        }
        // The next request starts with the executor up (`zend_activate()`),
        // whatever this one's shutdown (`Vm::ini_deactivate`) left.
        self.in_shutdown = false;
        self.executor_active = true;
        self.zend_direct_icall_ex = std::ptr::null_mut();
        crate::zend_execute::clear_method_recs();
        for (n, word) in self.callable_cache_used.iter_mut().enumerate() {
            let mut used = std::mem::take(word);
            while used != 0 {
                self.callable_cache[n * 64 + used.trailing_zeros() as usize].forget();
                used &= used - 1;
            }
        }
        debug_assert!(self.callable_cache.iter().all(|c| c.is_empty()));

        // What the objects hold, before the tables that hold the objects.
        crate::object::empty_objects();

        // 1. User functions: the static variables that were bound (methods'
        // too) are cleared and the functions leave the table, internal
        // functions stay. Nothing a drop runs here can reach the table:
        // destructors are off since the request's shutdown. php-src stops at the first
        // persistent function (`zend_hash_discard()` past
        // `EG(persistent_functions_count)`); here the pass goes back to
        // the length the previous reset of this VM left the table with.
        // Internal functions leave the table only at startup
        // (`disable_functions`) or together with their own registration
        // (the destructor fiber's), so the first ones are still these.
        let clean = self
            .clean_functions_len()
            .unwrap_or(self.preloaded_base.functions_len);
        debug_assert!(
            self.preloaded_base.functions_len > 0
                || self
                    .functions
                    .values()
                    .take(clean)
                    .all(|f| matches!(f, Func::Builtin(_)))
        );
        self.written.clear_functions();
        if clean != self.functions.len() {
            self.forget_functions(clean);
            crate::func::bump_func_table_version();
            let stamp = (
                crate::func::Handle::downgrade(&self.empty_code),
                self.functions.len(),
            );
            CLEAN_FUNCTIONS.with(|c| *c.borrow_mut() = Some(stamp));
        }

        // 2. Classes: the static properties, constants, defaults and enum
        // cases the request set are cleared and user classes leave the
        // table (without a look at them when it added no other). An
        // internal class stays under its own name only: an alias of one
        // (`class_alias('stdClass', 'foo')`) is the request's, like every
        // entry php-src's `shutdown_executor()` discards past the startup
        // classes. Kept, it would make the next request's `class foo {}`
        // "Cannot redeclare class stdClass".
        self.written.clear_classes();
        let mut dropped = false;
        let clean_lens = self.clean_class_lens();
        if !self.classes_clean() {
            let mut internal_alias_dropped = false;
            let look = clean_lens.is_none() || self.classes.internal_added();
            // (Internal classes leave the table only as they are registered:
            // the hidden ones. Preloaded classes and aliases sit below
            // `preloaded_base.classes_len` and stay intact.)
            let clean = clean_lens
                .map_or(self.preloaded_base.classes_len, |(len, _)| len)
                .max(self.preloaded_base.classes_len);
            debug_assert!(
                self.preloaded_base.classes_len > 0
                    || self
                        .classes
                        .values()
                        .take(clean)
                        .all(|c| c.flags & cflags::INTERNAL != 0)
            );
            self.classes.retain_from(clean, |key, c| {
                if look && c.flags & cflags::INTERNAL != 0 {
                    // The lowercase name is usually the very key (one
                    // pointer compare); the case-insensitive compare is
                    // left for the rest.
                    if *key == c.lc_name || key.as_bytes().eq_ignore_ascii_case(c.name.as_bytes()) {
                        return true;
                    }
                    internal_alias_dropped = true;
                }
                dropped = true;
                false
            });
            self.classes.settle();
            if internal_alias_dropped {
                self.internal_class_gen += 1;
            }
            let stamp = (
                crate::func::Handle::downgrade(&self.empty_code),
                self.classes.len(),
                0,
            );
            CLEAN_CLASSES.with(|c| *c.borrow_mut() = Some(stamp));
        }
        // Then the internal classes' static properties go back to their
        // initial values: after the user classes, as a subclass that does
        // not redeclare a static property shares its parent's cell.
        // Preloaded user classes are reset lazily via `self.written.clear_classes()`.
        let table = (self.classes.len(), self.internal_class_gen);
        if self.written.collected_at != Some(table) {
            self.written.collected_at = Some(table);
            self.written.with_statics = self
                .classes
                .values()
                .filter(|c| c.flags & cflags::INTERNAL != 0 && !c.static_props.is_empty())
                .cloned()
                .collect();
        }
        for c in &self.written.with_statics {
            reset_static_props(c);
        }
        // The declaration order lists the table's names: with nothing
        // dropped (a request that declared no class) it still does.
        if dropped || self.class_order.len() != self.classes.len() {
            // A request only appends to the order, so with the table back
            // at the length the last pass left it (startup + preloaded
            // classes), the order's first names are theirs, as they were.
            let n = self.classes.len();
            let pre_n = self.preloaded_base.classes_len;
            let pre_order = self.preloaded_base.class_order_len;
            let kept_whole = clean_lens == Some((n, n))
                && self.class_order.len() >= n
                && n.checked_sub(1)
                    .is_none_or(|last| self.is_internal_class(&self.class_order[last]));
            // Else (a VM's first request) all of these are looked at, but
            // not the names after them: a declared class's may be a string
            // of opcache's segment, whose lock this request has given up.
            if pre_n > 0 && n == pre_n && self.class_order.len() >= pre_order {
                self.class_order.truncate(pre_order);
            } else if kept_whole
                || self
                    .class_order
                    .get(..n)
                    .is_some_and(|first| first.iter().all(|name| self.is_internal_class(name)))
            {
                self.class_order.truncate(n);
            } else {
                let mut order = std::mem::take(&mut self.class_order);
                order.retain(|name| self.is_internal_class(name));
                self.class_order = order;
            }
        }
        let order_len = self.class_order.len();
        CLEAN_CLASSES.with(|c| {
            if let Some(stamp) = c.borrow_mut().as_mut() {
                stamp.2 = order_len;
            }
        });

        // Clear bound class declarations, units and parsed sources (preserving
        // any `opcache.preload` baseline entries).
        self.bound_decls.clear();
        for &(k, ref c) in &self.preloaded_base.bound_decls {
            self.bound_decls.insert(k, c.clone());
        }
        self.units.truncate(self.preloaded_base.units_len);
        crate::include::clear_reused_units();
        // `EG(partial_function_application_cache)`.
        crate::pfa::clear_request_cache();
        {
            let mut ps = self.parsed_sources.borrow_mut();
            ps.clear();
            for (k, v) in &self.preloaded_base.parsed_sources {
                ps.insert(k.clone(), v.clone());
            }
        }
        // (`CG(rtd_key_counter)` is set once, at startup: the numbers go
        // on in the next request.)
        // The linked classes kept for the next requests may be handed out
        // again; those of declarations no cached script holds are dropped.
        crate::classlink::end_request();

        // 3. User constants: none is left since the shutdown, unless they
        // were defined without a request.
        self.clean_user_constants();
        self.const_deprecation_guard.clear();

        // 4. Superglobals: reset symbol table in place (reusing the mixed
        // allocation when `cap <= 128`).
        let mut old = DeepRelease::new();
        old.clear_mixed_table(&mut self.globals, 128);
        old.finish();
        self.request_id = crate::vm::next_request_id();

        // 5. Autoloaders.
        self.autoloaders = Vec::new();
        self.autoloading.clear();

        // 6. Error & exception handlers.
        self.error_handlers.clear();
        self.exception_handlers.clear();
        self.in_error_handler = 0;
        self.eg_exception = None;
        self.eg_exception_pending = None;
        self.icall_thrown = None;
        self.last_error = None;
        self.last_fatal_error_backtrace = None;
        self.display_errors_off = false;
        self.error_msg_html_ready = false;
        self.reporting_oom = false;
        self.oom_returned = false;
        self.request_ending = false;
        self.startup_bailout = false;
        self.end_usage = 0;

        // 7. Output buffers.
        self.output.reset();
        self.output_handler_threw = false;

        // 8. Headers.
        self.headers_sent = false;
        self.response_mimetype = None;
        self.send_default_content_type = true;
        crate::builtins::headers::reset();

        // 9. INI settings: revert alterations back to server configuration.
        if self.ini.has_modified() {
            let mut sink: Vec<php_support::Diagnostic> = Vec::new();
            self.ini.deactivate(&mut sink);
            for n in ["error_reporting", "precision", "serialize_precision"] {
                self.sync_ini(n);
            }
        }

        // 10. Handle counter, object store and collector: emptied last
        // (below), once nothing of the request holds an object any more.

        // 11. Extensions and runtime subsystems.
        crate::auto_globals::reset();
        crate::weakref::reset();
        crate::lazy::reset();
        crate::typed_refs::reset();
        crate::builtins::dump::reset();
        crate::builtins::serial::forget();
        crate::interrupt::clear_interrupt();
        crate::object::set_destructors_enabled(true);
        // `zend_init_rsrc_list()`: every request numbers its resources from
        // `Resource id #1` (the request's streams were closed at shutdown).
        php_runtime::Resource::set_next_handle(1);

        // 12. Execution state.
        self.frames.clear();
        crate::zend_execute::drop_spare_symbol_table();
        self.fake_scope = None;
        self.zend_dim_obj = None;
        self.zend_gen_threw = None;
        self.gc_aliases.clear();
        self.include_setup = crate::include::IncludeSetup::default();
        self.zend_fe_iters.clear();
        self.zend_bridges.clear();
        self.zend_bare_icall = crate::vm::BareIcall::NONE;
        self.declared_lists = [None, None, None];
        self.included.clear();
        self.included_set.clear();
        self.attribute_call_sites.clear();
        self.exit_status = 0;
        self.shutdown_functions.clear();
        self.pending_throw = None;
        self.server_input_filter_keys = None;
        self.script_path = ZStr::empty();
        self.sapi_script_path = ZStr::empty();
        self.primary_script_name = None;
        self.argv.clear();
        self.depth = 0;
        self.stack_overflow_mark = None;
        self.once_flags.clear();
        self.tick_functions.clear();
        self.user_ticks.clear();
        self.ticks_count = 0;
        self.fiber_switch_block = 0;
        self.timeout_seconds = 0;
        self.rfc1867_uploaded_files.clear();
        self.fibers.clear();
        self.pending_call_dst = None;
        self.builtin_deprecation_reported = false;
        self.unwinding = false;
        self.dim_ctx = crate::ext::DimensionCtx::Read;
        self.prop_ctx = crate::ext::PropCtx::Read;
        self.ini_stage = crate::ext::IniStage::Runtime;
        self.request_info = php_sapi::RequestInfo::default();
        self.magic_call_name = None;
        self.main_return = Value::Null;
        // (The buffers are the VM's, not the next request's.)
        php_memlimit::cached(|| self.call_bufs.renew());
        self.prop_guards.clear();
        // The hooks and the opcode handlers are the process's: an extension
        // installs them once, at module startup.
        self.observer.renew();
        self.ext.reset();
        for (k, v) in &self.preloaded_base.halt_offsets {
            self.ext.halt_offsets.insert(k.clone(), *v);
        }
        // What a request in progress holds, as a fresh VM starts it: a
        // throw the tape left for its caller (an out-of-memory error in a
        // shutdown function), the include being opened, a trampoline being
        // entered, a write walk's variable, a resolved callable argument.
        self.tape_throw = None;
        self.bailouts = 0;
        self.unclean_shutdown = false;
        self.including = None;
        self.trampoline_entry = None;
        self.checked_callable = None;
        self.keep_parse_for_cache = false;
        self.cache_parse = None;
        self.eval_asked = None;
        self.zend_filename_override = None;
        self.trampoline_deprecation_raised = false;
        // Last: an aborted shutdown (a fatal error in a shutdown function)
        // leaves the request's objects to the drops above, which put their
        // handles back on the store's free list. What the request leaked to
        // cycles is freed with it, then the collector starts over
        // (`gc_reset()`), without the roots those releases buffered.
        crate::object::free_object_storage();
        #[cfg(debug_assertions)]
        crate::object::assert_none_left();
        crate::gc::request_startup(self.ini.get_bool("zend.enable_gc"));
        crate::object::reset_store();
        php_runtime::string::forget_lower_cased_copies();
    }
}

#[cfg(test)]
mod tests {
    use crate::{Vm, VmOptions};
    use php_runtime::ZStr;
    use std::cell::RefCell;
    use std::io::Write;
    use std::rc::Rc;

    #[derive(Clone, Default)]
    struct Sink(Rc<RefCell<Vec<u8>>>);

    impl Write for Sink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.borrow_mut().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// One function's `global $x` bound from the main script (which warms
    /// the statement's cache slot, `Code::global_binds`, for the main op array),
    /// then from a top-level `eval()` (another global-scope frame, with a
    /// variable of its own of that name), then from the main script again,
    /// with plain writes and `unset()` in each; twice, the second time after
    /// a request reset. Output from PHP 8.5.12.
    #[test]
    fn a_global_bind_follows_the_newest_global_scope_frame() {
        let src = br#"<?php
function g() { global $x; return $x; }
$x = 1;
for ($i = 0; $i < 3; $i++) { echo g(), ","; }
eval('echo g(), ","; $x = 7; echo g(), ","; unset($x); echo g() ?? "null", ","; $x = 8; echo g(), ",";');
echo g(), ",";
$x = 9;
echo g(), ",";
unset($x);
$x = 10;
echo g(), "\n";
"#;
        let sink = Sink::default();
        let mut vm = Vm::new(&VmOptions::default(), Box::new(sink.clone()));
        vm.run_script(src, "req1.php");
        vm.request_reset();
        vm.run_script(src, "req2.php");
        drop(vm);
        let out = String::from_utf8(sink.0.borrow().clone()).expect("UTF-8 output");
        assert_eq!(out, "1,1,1,1,7,null,8,8,9,10\n".repeat(2));
    }

    /// `function_exists()` of a script's name in mixed case, before and
    /// after the request declares the function, in two requests. Output from
    /// PHP 8.5.
    #[test]
    fn a_function_exists_once_its_request_declares_it() {
        let src = br"<?php
echo (int) function_exists('App\Made_In_This_Request');
eval('namespace App; function made_in_this_request() {}');
echo (int) function_exists('App\Made_In_This_Request');
echo (int) function_exists('\App\MADE_in_this_request');";
        let sink = Sink::default();
        let mut vm = Vm::new(&VmOptions::default(), Box::new(sink.clone()));
        vm.run_script(src, "req1.php");
        vm.request_reset();
        vm.run_script(src, "req2.php");
        drop(vm);
        assert_eq!(sink.0.borrow().as_slice(), b"011011");
    }

    /// `CG(rtd_key_counter)` is set at startup only: the next request's
    /// anonymous classes take the numbers after the last request's (a
    /// conditional class's runtime definition key took one), as on a
    /// php-fpm worker or `php -S` without opcache, which compile the
    /// script again each time (`zend_set_default_compile_time_values`).
    #[test]
    fn the_next_request_numbers_anonymous_classes_on() {
        let src = br#"<?php
if (true) { class K {} }
$c = get_class(new class {});
echo substr($c, strrpos($c, '$')), ",";
"#;
        let sink = Sink::default();
        let mut vm = Vm::new(&VmOptions::default(), Box::new(sink.clone()));
        vm.run_script(src, "req.php");
        vm.request_reset();
        vm.run_script(src, "req.php");
        drop(vm);
        assert_eq!(sink.0.borrow().as_slice(), b"$1,$3,");
    }

    /// An alias of an internal class is the request's: kept, the next
    /// request's `class foo {}` failed with "Cannot redeclare class
    /// stdClass" (a long-running php -S, after
    /// `Zend/tests/class_alias/class_alias_006.phpt`).
    #[test]
    fn request_reset_drops_aliases_of_internal_classes() {
        let sink = Sink::default();
        let mut vm = Vm::new(&VmOptions::default(), Box::new(sink.clone()));
        vm.run_script(b"<?php class_alias('stdclass', 'foo');", "req1.php");
        assert!(vm.classes.contains_key(&ZStr::from("foo")));
        vm.request_reset();
        assert!(!vm.classes.contains_key(&ZStr::from("foo")), "alias kept");
        assert!(
            vm.classes.contains_key(&ZStr::from("stdclass")),
            "stdClass dropped"
        );
        sink.0.borrow_mut().clear();
        vm.run_script(b"<?php class foo {} echo get_class(new foo);", "req2.php");
        assert_eq!(sink.0.borrow().as_slice(), b"foo");
    }

    /// The constants the compiler substitutes are listed again by each
    /// request, and the table stays the one it was while nothing in it
    /// changed: its fingerprint (a sort and a hash of some 2 700 names,
    /// asked for by every request that stores or loads a cached script)
    /// is then the one already taken. A table that did change is not the
    /// kept one: code compiled after it has the new value.
    #[test]
    fn request_reset_keeps_an_unchanged_table_of_substituted_constants() {
        let sink = Sink::default();
        let mut vm = Vm::new(&VmOptions::default(), Box::new(sink.clone()));
        let first = vm.ct_constants();
        let fingerprint = vm.compile_fingerprint();
        assert!(fingerprint.is_some());
        // A user constant is not in the table and leaves with its request.
        vm.run_script(b"<?php define('MINE', 1); const OTHER = 'x';", "req1.php");
        vm.request_reset();
        let second = vm.ct_constants();
        assert!(
            first.shares_table(&second),
            "an equal table was listed anew"
        );
        assert_eq!(vm.compile_fingerprint(), fingerprint);

        // One more internal constant: another table and fingerprint.
        vm.request_reset();
        vm.constants
            .insert(ZStr::from("BUZZS_CT_TEST"), php_runtime::Value::from(7_i64));
        let third = vm.ct_constants();
        assert!(!first.shares_table(&third), "a stale table was kept");
        let with_one_more = vm.compile_fingerprint();
        assert_ne!(with_one_more, fingerprint);
        sink.0.borrow_mut().clear();
        vm.run_script(b"<?php echo BUZZS_CT_TEST;", "req3.php");
        assert_eq!(sink.0.borrow().as_slice(), b"7");

        // The same names, one with another value.
        vm.request_reset();
        vm.constants
            .insert(ZStr::from("BUZZS_CT_TEST"), php_runtime::Value::from(8_i64));
        assert_ne!(vm.compile_fingerprint(), with_one_more);
        sink.0.borrow_mut().clear();
        vm.run_script(b"<?php echo BUZZS_CT_TEST;", "req4.php");
        assert_eq!(sink.0.borrow().as_slice(), b"8");

        // Back to the first request's constants: its fingerprint again.
        vm.request_reset();
        vm.constants.remove(&ZStr::from("BUZZS_CT_TEST"));
        assert_eq!(vm.compile_fingerprint(), fingerprint);
    }

    /// The request's constants are there for its last code, the
    /// `header_register_callback()` of a request without output, and gone
    /// when the post-deactivate hooks run: opcache's gives up the segment's
    /// lock, and from then on another process may overwrite the names the
    /// constants would be removed by.
    #[test]
    fn the_requests_constants_go_between_its_last_code_and_the_last_hooks() {
        thread_local! {
            static SEEN: RefCell<Vec<(&'static str, usize, bool, bool)>> =
                const { RefCell::new(Vec::new()) };
        }
        fn note(at: &'static str, vm: &Vm) {
            let has = |name: &str| vm.constants.contains_key(&ZStr::from(name));
            let seen = (
                at,
                vm.user_constants.len(),
                has("A_NAME"),
                has("PHP_VERSION"),
            );
            SEEN.with_borrow_mut(|s| s.push(seen));
        }
        let mut vm = Vm::new(&VmOptions::default(), Box::new(Sink::default()));
        vm.shutdown_hooks.push(|vm| note("shutdown", vm));
        vm.send_headers_hook = Some(|vm| {
            note("headers", vm);
            true
        });
        vm.post_deactivate_hooks.push(|vm| note("last", vm));
        for _ in 0..2 {
            vm.run_script(
                b"<?php define('A_NAME', 'a value'); const ANOTHER_NAME = [A_NAME];
                class A_Class {}",
                "consts.php",
            );
            vm.request_reset();
            assert_eq!(
                SEEN.take(),
                [
                    ("shutdown", 2, true, true),
                    ("headers", 2, true, true),
                    ("last", 0, false, true)
                ]
            );
        }
    }

    /// `f(...)` of the next request's `func` is not the closure the cache
    /// kept for the previous request's `func` (Zend/tests/closures/
    /// `closure_061` then `gh8083` on one php -S).
    #[test]
    fn request_reset_empties_the_first_class_callable_cache() {
        let sink = Sink::default();
        let mut vm = Vm::new(&VmOptions::default(), Box::new(sink.clone()));
        vm.run_script(b"<?php function func($arg) {} $c = func(...);", "req1.php");
        vm.request_reset();
        sink.0.borrow_mut().clear();
        vm.run_script(
            b"<?php function func() {} echo (new ReflectionFunction(func(...)))->getNumberOfParameters();",
            "req2.php",
        );
        assert_eq!(sink.0.borrow().as_slice(), b"0");
    }

    /// What a request leaked to cycles (through properties, a reference to
    /// the object itself, an array holding a reference to itself) is freed
    /// by the reset, and the next request's collector finds none of it
    /// (`gc_collect_cycles()` gave 60 on the php -S that ran such a
    /// script before; php-src frees it with the request's memory).
    #[test]
    fn request_reset_frees_what_the_request_leaked_to_cycles() {
        let sink = Sink::default();
        let mut vm = Vm::new(&VmOptions::default(), Box::new(sink.clone()));
        vm.run_script(
            b"<?php class N { public $p; }
            for ($i = 0; $i < 3; $i++) {
                $a = new N; $b = new N; $a->p = $b; $b->p = $a;
                $o = new N; $o->p = &$o;
                $r = [new N]; $r[] = &$r;
            }
            unset($a, $b, $o, $r);",
            "req1.php",
        );
        let leaked: Vec<php_runtime::ObjWeak> = crate::object::live_objects()
            .iter()
            .map(php_runtime::Obj::downgrade)
            .collect();
        assert_eq!(leaked.len(), 8, "three pairs and the last two self-cycles");
        vm.request_reset();
        assert!(
            leaked.iter().all(|w| w.upgrade().is_none()),
            "a cycle outlived its request"
        );
        sink.0.borrow_mut().clear();
        vm.run_script(b"<?php echo gc_collect_cycles();", "req2.php");
        assert_eq!(sink.0.borrow().as_slice(), b"0");
    }

    /// A worker-mode request puts back the directives it changed, whether
    /// or not the worker script had set them first, and leaves the
    /// worker's own values.
    #[test]
    fn worker_ini_restore_undoes_the_requests_changes_only() {
        let mut vm = Vm::new(&VmOptions::default(), Box::new(Sink::default()));
        let mut diag: Vec<php_support::Diagnostic> = Vec::new();
        assert!(vm.ini.ini_set("precision", b"10", &mut diag).is_some());
        let snapshot = vm.worker_ini_snapshot();
        assert_eq!(snapshot.len(), 1);
        assert!(vm.ini.ini_set("precision", b"5", &mut diag).is_some());
        assert!(vm
            .ini
            .ini_set("serialize_precision", b"3", &mut diag)
            .is_some());
        vm.worker_ini_restore(&snapshot);
        assert_eq!(vm.ini.get("precision"), Some(&b"10"[..]));
        assert_eq!(vm.ini.get("serialize_precision"), Some(&b"-1"[..]));
        assert_eq!(vm.worker_ini_snapshot(), snapshot);
    }

    /// A worker-mode request runs the shutdown functions it registered, in
    /// order, and none the worker script registered before it.
    #[test]
    fn worker_shutdown_functions_run_from_the_base_and_are_forgotten() {
        let sink = Sink::default();
        let mut vm = Vm::new(&VmOptions::default(), Box::new(sink.clone()));
        let call = |s: &str| {
            (
                php_runtime::Value::string("printf"),
                vec![php_runtime::Value::string(s)],
            )
        };
        vm.shutdown_functions.push(call("worker"));
        vm.shutdown_functions.push(call("one"));
        vm.shutdown_functions.push(call("two"));
        vm.worker_run_shutdown_functions(1);
        vm.flush_stdout();
        assert_eq!(sink.0.borrow().as_slice(), b"onetwo");
        assert_eq!(vm.shutdown_functions.len(), 1);
    }

    thread_local! {
        static HOOK_RUNS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    }

    fn count_hook(_: &mut Vm) {
        HOOK_RUNS.with(|n| n.set(n.get() + 1));
    }

    /// An extension's request shutdown runs once per request, as
    /// `php_request_shutdown()` runs `RSHUTDOWN`: the reset after a
    /// request that went through `Vm::shutdown` does not run it again; a
    /// request reset without one (an aborted request) still runs it.
    #[test]
    fn request_reset_runs_shutdown_hooks_once() {
        let sink = Sink::default();
        let mut vm = Vm::new(&VmOptions::default(), Box::new(sink.clone()));
        vm.shutdown_hooks.push(count_hook);
        HOOK_RUNS.with(|n| n.set(0));
        vm.run_script(b"<?php echo 1;", "req1.php");
        assert_eq!(HOOK_RUNS.with(std::cell::Cell::get), 1);
        vm.request_reset();
        assert_eq!(HOOK_RUNS.with(std::cell::Cell::get), 1, "hooks ran twice");
        // A reset with no shutdown before it runs them.
        vm.request_reset();
        assert_eq!(HOOK_RUNS.with(std::cell::Cell::get), 2);
    }

    /// A VM serving several requests lists the same classes in each, in
    /// the same order, also after a request aliased an internal class.
    #[test]
    fn declared_classes_are_the_same_in_each_request() {
        let sink = Sink::default();
        let mut vm = Vm::new(&VmOptions::default(), Box::new(sink.clone()));
        let script: &[u8] = b"<?php
            $before = get_declared_classes();
            class P {} class Q extends P {}
            if (!class_exists('S', false)) { class_alias('stdClass', 'S'); }
            $d = get_declared_classes();
            echo count($before), ' ', count($d) - count($before), ' ',
                implode(',', array_slice($d, -2)), ' ', md5(implode(',', $before)), \"\n\";";
        let mut runs = Vec::new();
        for i in 0..4 {
            vm.run_script(script, &format!("req{i}.php"));
            vm.request_reset();
            runs.push(std::mem::take(&mut *sink.0.borrow_mut()));
        }
        // P and Q are hoisted (declared before the script runs); the
        // alias, by its lower-case name, comes last.
        let first = String::from_utf8_lossy(&runs[0]).into_owned();
        assert!(first.contains(" 1 Q,s "), "{first:?}");
        for r in &runs[1..] {
            assert_eq!(
                String::from_utf8_lossy(r),
                String::from_utf8_lossy(&runs[0])
            );
        }
    }

    /// Two requests in a row on one VM, each declaring functions, classes
    /// (one extending an internal class) and an alias: the second sees
    /// none of the first's (no "Cannot redeclare") and its own in
    /// declaration order, the alias last under its lower-case name
    /// (`get_declared_classes()`, as php8.5 prints it).
    #[test]
    fn request_reset_between_requests_that_declare_classes() {
        let sink = Sink::default();
        let mut vm = Vm::new(&VmOptions::default(), Box::new(sink.clone()));
        let script: &[u8] = b"<?php
            echo function_exists('fa') ? 'stale ' : '', class_exists('A', false) ? 'stale ' : '';
            function fa() { static $n = 0; return ++$n; }
            class A extends Exception { public static $s = 0; }
            class B extends A {}
            class_alias('B', 'C');
            A::$s++; fa(); echo fa(), A::$s, ' ';
            $d = get_declared_classes();
            echo implode(',', array_slice($d, -2)), \"\n\";";
        vm.run_script(script, "req1.php");
        vm.request_reset();
        vm.run_script(script, "req2.php");
        let out = String::from_utf8_lossy(&sink.0.borrow()).into_owned();
        // Hoisted declarations come first: the script sees its own.
        assert_eq!(out, "stale stale 21 B,c\n".repeat(2));
    }

    /// The VM's script cache serves a file's unit to a later request with
    /// its run-time caches cleared: a property default reading `A::LIST`
    /// cached in request 1 does not answer request 2, which never declared
    /// `A` (as php-src, whose run-time caches are per request: `Class "A"
    /// not found`).
    #[test]
    fn a_cached_include_keeps_no_class_of_an_earlier_request() {
        let dir = std::env::temp_dir().join(format!("phprust-stale-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.php"), "<?php class A { const LIST = [1, 2]; }").unwrap();
        std::fs::write(
            dir.join("b.php"),
            "<?php class B { public static $x = A::LIST; }",
        )
        .unwrap();
        let d = dir.display();
        let req = |with_a: bool| {
            format!(
                "<?php {} require '{d}/b.php';
                try {{ echo count(B::$x), \"\\n\"; }} catch (Error $e) {{ echo $e->getMessage(), \"\\n\"; }}",
                if with_a { format!("require '{d}/a.php';") } else { String::new() }
            )
        };
        let sink = Sink::default();
        let mut vm = Vm::new(&VmOptions::default(), Box::new(sink.clone()));
        vm.run_script(req(true).as_bytes(), "req1.php");
        vm.request_reset();
        vm.run_script(req(false).as_bytes(), "req2.php");
        let out = String::from_utf8_lossy(&sink.0.borrow()).into_owned();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(out, "2\nClass \"A\" not found\n");
    }

    /// The end of a request drops what the request set in its classes and
    /// functions, a property hook's static variables too, and has nothing
    /// to do with a class nothing was asked of.
    #[test]
    fn request_reset_goes_through_what_the_request_wrote() {
        let sink = Sink::default();
        let mut vm = Vm::new(&VmOptions::default(), Box::new(sink.clone()));
        let script: &[u8] = b"<?php
            const N = 2;
            enum E: string { case A = 'a'; }
            class Idle {
                const C = N; public $p = N; static $s = [1];
                function f() { static $n = 0; return ++$n; }
            }
            class Used {
                const C = N + 1; public $p = N; static $s = N; static $o;
                public int $h { get { static $n = 5; return ++$n; } }
            }
            Used::$o = new Used; Used::$s++; Used::$s++; Used::$o->h;
            echo Used::C, Used::$s, Used::$o->p, Used::$o->h, E::from('a')->name, \"\\n\";";
        for i in 0..3 {
            vm.run_script(script, &format!("req{i}.php"));
            let w = &vm.written;
            assert!(!w.functions.borrow().is_empty() && !w.consts.borrow().is_empty());
            assert!(!w.statics.borrow().is_empty() && !w.classes.borrow().is_empty());
            assert!(w
                .functions
                .borrow()
                .iter()
                .all(|f| f.name.as_bytes() != b"f"));
            assert!(w
                .consts
                .borrow()
                .iter()
                .all(|k| k.class.as_bytes() != b"Idle"));
            assert!(w
                .classes
                .borrow()
                .iter()
                .all(|c| c.name.as_bytes() != b"Idle"));
            vm.request_reset();
            let w = &vm.written;
            assert!(w.functions.borrow().is_empty() && w.consts.borrow().is_empty());
            assert!(w.statics.borrow().is_empty() && w.classes.borrow().is_empty());
        }
        // (`/usr/bin/php8.5` prints this line.)
        assert_eq!(sink.0.borrow().as_slice(), b"3427A\n".repeat(3));
    }

    /// A VM dropped without a reset leaves the functions of a script that
    /// is kept (here by the test) without static variables too.
    #[test]
    fn a_dropped_vm_leaves_no_static_variables() {
        let mut vm = Vm::new(&VmOptions::default(), Box::new(Sink::default()));
        vm.run_script(
            b"<?php function f() { static $o; $o ??= new stdClass; return $o; } f();",
            "req.php",
        );
        let Some(crate::func::Func::User(f)) = vm.functions.get(&ZStr::from("f")).cloned() else {
            panic!("f is declared");
        };
        assert!(!f.statics().borrow().is_empty());
        drop(vm);
        assert!(f.statics().borrow().is_empty() && !f.was_used());
    }

    /// The static variables of a method start over with each request, and
    /// what they hold goes with the request that set it: in a class the
    /// script cache keeps, for an inherited method and one of a trait. A
    /// function is listed for the reset once however often it binds one;
    /// the closure cached for a method without any still goes with the
    /// request.
    #[test]
    fn request_reset_clears_the_static_variables_of_methods() {
        let dir = std::env::temp_dir().join(format!("phprust-mstat-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("c.php"),
            "<?php
            class P {
                function n() { static $n = 0, $o; $o ??= new stdClass; return ++$n; }
                static function s() { static $a = []; $a[] = new stdClass; return count($a); }
            }
            class K extends P { function plain() { return 1; } }
            trait T { function t() { static $t = 0, $o; $o ??= new stdClass; return ++$t; } }
            class U { use T; }
            class Q { function f() { return 7; } function g() { return $this->f(...); } }",
        )
        .unwrap();
        let req = format!(
            "<?php require '{}/c.php';
            $p = new P; $k = new K; $u = new U; $q = new Q;
            $p->n(); $k->n(); $u->t(); P::s(); K::s();
            echo $p->n(), $k->n(), $u->t(), P::s(), K::s(), ' ', $k->plain(), ($q->g())(), \"\\n\";",
            dir.display()
        );
        let sink = Sink::default();
        let mut vm = Vm::new(&VmOptions::default(), Box::new(sink.clone()));
        for name in ["req1.php", "req2.php", "req3.php"] {
            vm.run_script(req.as_bytes(), name);
            // `P::n`, `U::t` and `P::s`.
            assert_eq!(vm.written.functions.borrow().len(), 3);
            // (Debug builds: the reset asserts that no object is left.)
            vm.request_reset();
        }
        let out = String::from_utf8_lossy(&sink.0.borrow()).into_owned();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(out, "34234 17\n".repeat(3));
    }

    /// A file's functions declared when their `if` runs are bound under the
    /// compiler's own lower-case name, the same string in every request:
    /// each request of the compiled file still starts without them, finds
    /// them in any case once declared, and runs the namespace's function
    /// or the global one at each call site anew.
    #[test]
    fn request_reset_forgets_the_functions_a_file_declares_on_the_way() {
        let dir = std::env::temp_dir().join(format!("phprust-cfn-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("h.php"),
            "<?php
            namespace App;
            echo function_exists('App\\Helper') ? 'stale ' : '';
            echo function_exists('app\\lower') ? 'stale ' : '';
            if (!function_exists('App\\Helper')) {
                function Helper($s) { return strlen($s) . count([$s]); }
            }
            if (!function_exists('app\\lower')) {
                function lower() { static $n = 0; return ++$n; }
            }
            echo Helper('abc'), ' ', helper('de'), ' ', lower(), LOWER(), ' ',
                \\function_exists('app\\helper') ? 'y' : 'n',
                function_exists('app\\lower') ? 'y' : 'n',
                function_exists('App\\strlen') ? 'y' : 'n', \"\\n\";",
        )
        .unwrap();
        let req = format!("<?php require '{}/h.php';", dir.display());
        let sink = Sink::default();
        let mut vm = Vm::new(&VmOptions::default(), Box::new(sink.clone()));
        let builtins = vm.functions.len();
        for name in ["req1.php", "req2.php", "req3.php"] {
            vm.run_script(req.as_bytes(), name);
            for lc in ["app\\helper", "app\\lower"] {
                assert!(
                    matches!(
                        vm.functions.get(&ZStr::from(lc)),
                        Some(crate::func::Func::User(_))
                    ),
                    "{lc} in {name}"
                );
            }
            assert_eq!(vm.functions.len(), builtins + 2);
            vm.request_reset();
            assert_eq!(vm.functions.len(), builtins);
        }
        let out = String::from_utf8_lossy(&sink.0.borrow()).into_owned();
        let _ = std::fs::remove_dir_all(&dir);
        // (`/usr/bin/php8.5` prints this line for the file.)
        assert_eq!(out, "31 21 12 yyn\n".repeat(3));
    }

    /// The defaults of a class are told to be the same in every request
    /// (`Class::defaults_last`) when they are literals and nothing is
    /// computed with them: static properties with literal defaults, or
    /// without one, do not change that (its own, a parent's, a trait's);
    /// a static property, a constant or a default with an expression does.
    #[test]
    fn literal_static_properties_leave_a_class_its_lasting_defaults() {
        let sink = Sink::default();
        let mut vm = Vm::new(&VmOptions::default(), Box::new(sink.clone()));
        vm.run_script(
            b"<?php
            const N = 2;
            trait Macros { protected static $macros = []; }
            class Lit { use Macros; public $p = [1]; public int $n = 3; static $s = 1; static ?int $t; }
            class Sub extends Lit { public $q = 'q'; }
            class StatExpr { public $p = 1; static $s = N + 1; }
            class SubExpr extends StatExpr { public $q = 'q'; }
            class ConstExpr_ { const C = N * 2; public $p = 1; static $s = 1; }
            class PropExpr { public $p = N; static $s = 1; }
            foreach (['Lit', 'Sub', 'StatExpr', 'SubExpr', 'ConstExpr_', 'PropExpr'] as $c) { new $c; }
            echo Lit::$s, StatExpr::$s, SubExpr::$s, ConstExpr_::C, (new PropExpr)->p;",
            "defaults.php",
        );
        let last = |vm: &Vm, name: &str| {
            let cls = vm.find_class(name.as_bytes()).expect("the class");
            cls.defaults_last()
        };
        assert!(last(&vm, "lit"));
        assert!(last(&vm, "sub"));
        assert!(!last(&vm, "statexpr"));
        assert!(!last(&vm, "subexpr"));
        assert!(!last(&vm, "constexpr_"));
        assert!(!last(&vm, "propexpr"));
        // (`/usr/bin/php8.5` prints this for the script.)
        assert_eq!(String::from_utf8_lossy(&sink.0.borrow()), "13342");
    }

    /// The functions of files are in the table again in each request, those
    /// of the files it includes, in the order it includes them, with fresh
    /// static variables, whatever the requests before declared: before and
    /// after them functions declared on the way, a name another file has
    /// taken, a file that declares nothing more after its first function.
    /// (`/usr/bin/php8.5` prints these lines, request by request.)
    #[test]
    fn functions_of_files_come_back_as_the_request_includes_them() {
        let dir = std::env::temp_dir().join(format!("phprust-hoist-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = |name: &str, code: &str| std::fs::write(dir.join(name), code).unwrap();
        file(
            "a.php",
            "<?php function A1() { static $n = 0; return 'a' . ++$n; } function a2() { return A1(); }
            if (!function_exists('late')) { function late() { return 'late-a'; } }",
        );
        file(
            "b.php",
            "<?php function b1() { static $n = 5; return 'b' . ++$n; } function b2() { return late() . b1(); }",
        );
        file(
            "c.php",
            "<?php function c1() { return 'c'; } function b1() { return 'cb'; }",
        );
        let sink = Sink::default();
        let mut vm = Vm::new(&VmOptions::default(), Box::new(sink.clone()));
        let run = |vm: &mut Vm, includes: &str, calls: &str| {
            sink.0.borrow_mut().clear();
            let script = format!(
                "<?php chdir('{}');
                echo count(get_defined_functions()['user']), ' ';
                foreach (explode(' ', '{includes}') as $f) {{ require \"./$f.php\"; }}
                echo {calls}, ' ', implode(',', get_defined_functions()['user']);",
                dir.display()
            );
            vm.run_script(script.as_bytes(), "main.php");
            vm.request_reset();
            String::from_utf8_lossy(&sink.0.borrow()).replace(&*dir.to_string_lossy(), "")
        };
        let ab = "0 a1a2late-ab6 a1,a2,late,b1,b2";
        for _ in 0..3 {
            assert_eq!(run(&mut vm, "a b", "a2(), A2(), b2()"), ab);
        }
        for _ in 0..2 {
            assert_eq!(
                run(&mut vm, "b a", "b2(), a2()"),
                "0 late-ab6a1 b1,b2,a1,a2,late"
            );
            assert_eq!(run(&mut vm, "a", "late(), a2()"), "0 late-aa1 a1,a2,late");
            assert_eq!(run(&mut vm, "c", "c1(), b1()"), "0 ccb c1,b1");
            assert_eq!(run(&mut vm, "a b", "a2(), A2(), b2()"), ab);
            let taken = run(&mut vm, "c b", "1");
            assert!(
                taken.contains("Cannot redeclare function b1() (previously declared in /c.php:1) in /b.php on line 1"),
                "{taken}"
            );
        }
        assert_eq!(run(&mut vm, "a b", "a2(), A2(), b2()"), ab);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A reset after a request that declared no function skips its pass
    /// over the function table; a request declaring one after such
    /// requests still loses it (and its static variables) at the next
    /// reset, and the internal functions stay throughout.
    #[test]
    fn request_reset_drops_functions_declared_after_requests_without_any() {
        let sink = Sink::default();
        let mut vm = Vm::new(&VmOptions::default(), Box::new(sink.clone()));
        let plain: &[u8] =
            b"<?php echo function_exists('fb') ? 'stale' : 'none', ' ', strlen('abc'), \"\n\";";
        let declaring: &[u8] = b"<?php
            echo function_exists('fb') ? 'stale ' : '';
            function fb() { static $n = 0; return ++$n; }
            fb(); echo fb(), \"\n\";";
        vm.run_script(plain, "r1.php");
        vm.request_reset();
        let builtins = vm.functions.len();
        vm.run_script(plain, "r2.php");
        vm.request_reset();
        assert_eq!(vm.functions.len(), builtins);
        vm.run_script(declaring, "r3.php");
        vm.request_reset();
        assert!(vm.functions.get(&ZStr::from("fb")).is_none());
        assert_eq!(vm.functions.len(), builtins);
        vm.run_script(plain, "r4.php");
        vm.request_reset();
        vm.run_script(declaring, "r5.php");
        let out = String::from_utf8_lossy(&sink.0.borrow()).into_owned();
        assert_eq!(out, "none 3\nnone 3\nstale 2\nnone 3\nstale 2\n");
    }

    #[test]
    fn request_reset_drops_user_declarations_and_resets_state() {
        let sink = Sink::default();
        let mut vm = Vm::new(&VmOptions::default(), Box::new(sink.clone()));
        vm.run_script(
            b"<?php
            function test_user_fn() { static $s = 1; return ++$s; }
            class TestUserClass { public static $prop = 42; }
            define('TEST_USER_CONST', 'hello');
            $test_global = 'foo';
            $obj = new stdClass;
            ini_set('precision', '20');
            echo TEST_USER_CONST;
            ",
            "req1.php",
        );
        assert_eq!(sink.0.borrow().as_slice(), b"hello");

        assert!(vm.functions.get(&ZStr::from("test_user_fn")).is_some());
        assert!(vm.classes.get(&ZStr::from("testuserclass")).is_some());
        assert_eq!(vm.precision, 20);

        vm.request_reset();

        assert!(
            vm.functions.get(&ZStr::from("test_user_fn")).is_none(),
            "user function must be dropped"
        );
        assert!(
            vm.classes.get(&ZStr::from("testuserclass")).is_none(),
            "user class must be dropped"
        );
        assert!(
            vm.constants.get(&ZStr::from("TEST_USER_CONST")).is_none(),
            "user constant must be dropped"
        );
        assert_eq!(vm.precision, 14, "INI must be restored");
        assert!(vm.globals.is_empty(), "globals must be empty");

        // Run a second script on the same persistent VM: object handle starts at #1
        sink.0.borrow_mut().clear();
        vm.run_script(
            b"<?php
            $o = new stdClass;
            var_dump($o);
            ",
            "req2.php",
        );
        let out = String::from_utf8_lossy(&sink.0.borrow()).into_owned();
        assert!(
            out.contains("object(stdClass)#1"),
            "handle counter must start at #1, got: {out}"
        );
    }

    #[test]
    fn request_reset_preserves_ct_constants_across_user_defines_and_invalidates_on_internal_change()
    {
        let sink = Sink::default();
        let mut vm = Vm::new(&VmOptions::default(), Box::new(sink));
        let first = vm.ct_constants();
        let v0 = vm.constants.version();
        vm.run_script(
            b"<?php define('REQ_USER_C1', 123); const REQ_USER_C2 = 'abc'; echo REQ_USER_C1;",
            "req1.php",
        );
        // User constants must not bump the internal constants version.
        assert_eq!(vm.constants.version(), v0);
        vm.request_reset();
        assert_eq!(vm.constants.version(), v0);
        let second = vm.ct_constants();
        assert!(
            first.shares_table(&second),
            "ct_constants must stay cached without rebuilding after user define() + reset"
        );
        assert!(vm.constants.get(&ZStr::from("REQ_USER_C1")).is_none());
        assert!(vm.constants.get(&ZStr::from("REQ_USER_C2")).is_none());

        // Direct internal mutation bumps version and rebuilds immediately.
        vm.constants.insert(
            ZStr::from("DIRECT_INTERNAL_CONST"),
            php_runtime::Value::Int(99),
        );
        assert_ne!(vm.constants.version(), v0);
        let third = vm.ct_constants();
        assert!(!first.shares_table(&third));
        vm.constants.remove(&ZStr::from("DIRECT_INTERNAL_CONST"));
    }

    #[test]
    fn request_reset_reuses_globals_call_bufs_and_clears_abnormal_state() {
        let sink = Sink::default();
        let mut vm = Vm::new(&VmOptions::default(), Box::new(sink.clone()));
        // Exercise >8 args + globals + abnormal bailout fields.
        vm.run_script(
            b"<?php
            $g1 = 'hello';
            $g2 = [1, 2, 3];
            $s = sprintf('%d-%d-%d-%d-%d-%d-%d-%d-%d-%d', 1,2,3,4,5,6,7,8,9,10);
            echo $s;
            ",
            "req1.php",
        );
        vm.display_errors_off = true;
        vm.unwinding = true;
        vm.zend_filename_override = Some((ZStr::from("stale.php"), 99));
        vm.trampoline_deprecation_raised = true;
        vm.keep_parse_for_cache = true;
        vm.primary_script_name = Some(ZStr::from("old.php"));
        vm.server_input_filter_keys = Some(vec![ZStr::from("FOO")]);

        vm.request_reset();

        assert!(!vm.display_errors_off);
        assert!(!vm.unwinding);
        assert!(vm.zend_filename_override.is_none());
        assert!(!vm.trampoline_deprecation_raised);
        assert!(!vm.keep_parse_for_cache);
        assert!(vm.primary_script_name.is_none());
        assert!(vm.server_input_filter_keys.is_none());
        assert!(vm.globals.is_empty());
        assert!(vm.declared_lists.iter().all(Option::is_none));

        sink.0.borrow_mut().clear();
        vm.run_script(
            b"<?php var_dump(isset($g1), isset($g2), count($GLOBALS) >= 0);",
            "req2.php",
        );
        let out = String::from_utf8_lossy(&sink.0.borrow()).into_owned();
        assert_eq!(out, "bool(false)\nbool(false)\nbool(true)\n");
    }
}
