// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Request reset restoring clean VM state across request boundaries
//! without rebuilding the VM (for persistent worker SAPIs such as `mod_php`).

use crate::class::cflags;
use crate::func::Func;
use crate::vm::{Throw, Vm};
use php_runtime::{Value, ZStr};
use std::cell::RefCell;
use std::rc::{Rc, Weak};

thread_local! {
    /// The function table the last full pass of [`Vm::request_reset`] on
    /// this thread left: its VM (by the VM's own `empty_code`, which the
    /// `Weak` keeps from being reused by another VM) and its length.
    static CLEAN_FUNCTIONS: RefCell<Option<(Weak<crate::opcode::Code>, usize)>> =
        const { RefCell::new(None) };
    /// The same for the class table: what the last full pass left.
    static CLEAN_CLASSES: RefCell<Option<(Weak<crate::opcode::Code>, usize, usize)>> =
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

/// Lets go of a value the request owned. Under fast shutdown it is not
/// destroyed: its blocks go with the request's heap, and the objects it
/// holds are freed by the object store's pass (`zend_destroy_static_vars`
/// and the static members are skipped by php-src's `fast_shutdown` too).
#[inline]
fn abandon<T>(v: T) {
    if fast_shutdown() {
        std::mem::forget(v);
    } else {
        drop(v);
    }
}

/// Empties a function's static variables at the request's end.
pub(crate) fn clear_statics(statics: &RefCell<Vec<Option<php_runtime::PhpRef>>>) {
    let mut statics = statics.borrow_mut();
    if fast_shutdown() {
        statics.drain(..).for_each(std::mem::forget);
    } else {
        statics.clear();
    }
}

/// A user class at the end of its request: what its static variables,
/// static properties, constants, defaults and enum cases hold is dropped.
fn clear_user_class(c: &crate::class::Class) {
    // Few classes have a method that declares static variables; a request
    // of an application ends with thousands of methods that do not.
    if c.has_method_statics() {
        for m in c.methods.values() {
            // Unrun methods' static variables are empty (`clear_function`).
            if let Func::User(u) = &m.func {
                if u.code.was_used() {
                    clear_statics(&u.statics);
                }
            }
        }
    }
    for p in &c.static_props {
        abandon(std::mem::replace(&mut *p.cell.borrow_mut(), Value::Null));
    }
    // Only what the request wrote: an untouched class keeps its pages
    // shared with the php-fpm master (see `ResetCell`).
    for k in &c.consts {
        k.value.clear_with(|| None);
    }
    if !c.defaults_last.get() {
        c.defaults.clear_with(|| None);
        c.clear_defaults_raw();
    }
    c.enum_cases.clear_with(Default::default);
}

/// An internal class at the end of a request: its static properties go
/// back to their initial values and its constants, defaults and enum cases
/// are evaluated again when next used. `Closure`'s first-class-callable
/// cache (`f(...)`, see `closure.rs`) lives in its enum cases: its closures
/// are the request's objects, and a function of the next request may have
/// the same name.
fn reset_internal_class(c: &crate::class::Class) {
    for p in &c.static_props {
        if let Some(crate::class::ConstExpr::Value(init)) = &p.default {
            *p.cell.borrow_mut() = init.clone();
        } else {
            *p.cell.borrow_mut() = Value::Null;
        }
        if !p.initialized.get() {
            p.initialized.set(true);
        }
    }
    for k in &c.consts {
        k.value.clear_with(|| None);
    }
    c.defaults.clear_with(|| None);
    c.clear_defaults_raw();
    c.enum_cases.clear_with(Default::default);
}

thread_local! {
    /// The SAPI frees the request's heap at once after the reset
    /// ([`Vm::set_fast_shutdown`]).
    static FAST_SHUTDOWN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether the request's heap is freed at once after the reset.
pub(crate) fn fast_shutdown() -> bool {
    FAST_SHUTDOWN.with(std::cell::Cell::get)
}

impl Vm {
    /// Whether [`Vm::request_reset`] takes php-src's fast shutdown
    /// (`zend_mm_shutdown` frees the request's heap at once, so
    /// `shutdown_executor()` does not destroy the symbol table, the static
    /// variables and members, nor the property values of live objects):
    /// what it then leaves is abandoned, for a SAPI that calls
    /// `php_memlimit::discard_request_heap()` right after the reset and
    /// then [`Vm::after_heap_discard`]. Only sound on a thread with a
    /// `php_memlimit::persistent_heap()`, where the request's heap holds
    /// nothing but its values.
    pub fn set_fast_shutdown(on: bool) {
        FAST_SHUTDOWN.with(|f| f.set(on));
    }

    /// What [`Vm::request_reset`] leaves undone under
    /// [`Vm::set_fast_shutdown`], once the request's heap is gone: the next
    /// request's symbol table.
    pub fn after_heap_discard(&mut self) {
        self.globals = php_runtime::HashTable::with_capacity_mixed(64);
    }

    /// Whether the class table holds no user class and no alias: it has
    /// the length the last full pass of [`Vm::request_reset`] left this
    /// VM's table with. A request only adds classes (a declaration, an
    /// alias), so an equal length means none was added.
    fn classes_clean(&self) -> bool {
        CLEAN_CLASSES.with(|c| {
            c.borrow().as_ref().is_some_and(|(vm, len, _)| {
                std::ptr::eq(vm.as_ptr(), Rc::as_ptr(&self.empty_code))
                    && *len == self.classes.len()
            })
        })
    }

    /// The class table's and the declaration order's lengths the last
    /// full pass of [`Vm::request_reset`] left this VM with.
    fn clean_class_lens(&self) -> Option<(usize, usize)> {
        CLEAN_CLASSES.with(|c| {
            c.borrow().as_ref().and_then(|(vm, len, order)| {
                std::ptr::eq(vm.as_ptr(), Rc::as_ptr(&self.empty_code)).then_some((*len, *order))
            })
        })
    }

    /// The length the last pass of [`Vm::request_reset`] left this VM's
    /// function table with, all of it internal functions (see there).
    fn clean_functions_len(&self) -> Option<usize> {
        CLEAN_FUNCTIONS.with(|c| {
            c.borrow().as_ref().and_then(|(vm, len)| {
                std::ptr::eq(vm.as_ptr(), Rc::as_ptr(&self.empty_code)).then_some(*len)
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
            self.ini_stage = crate::ext::IniStage::Restore;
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

    /// Worker mode: runs the extensions' hooks for `phase`.
    pub fn worker_run_hooks(&mut self, phase: crate::ext::WorkerPhase) {
        for hook in self.worker_hooks.clone() {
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
        self.output = php_support::output::OutputStack::new();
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

    /// Restores clean start-of-request state on a persistent VM instance:
    /// drops user functions, classes and constants, resets superglobals,
    /// statics, autoloaders, error handlers, output buffers, headers, INI,
    /// handle counter and extension state.
    #[allow(clippy::too_many_lines)] // php_request_shutdown()'s steps, in order
    pub fn request_reset(&mut self) {
        // The extensions' request shutdown (`RSHUTDOWN`) runs once per
        // request, as `php_request_shutdown()` runs it: when `Vm::shutdown`
        // ran (it sets `request_ending` first and always reaches its
        // `run_shutdown_hooks()`), the hooks are not run a second time.
        if !self.in_shutdown && !self.request_ending {
            self.in_shutdown = true;
            self.run_shutdown_hooks();
        }
        // The next request starts with the executor up (`zend_activate()`),
        // whatever this one's shutdown (`Vm::ini_deactivate`) left.
        self.in_shutdown = false;
        self.executor_active = true;
        self.zend_direct_icall_ex = std::ptr::null_mut();
        crate::zend_execute::clear_method_recs();
        *self.callable_cache =
            std::array::from_fn(|_| crate::zend_execute::CallableByName::default());

        // 1. User functions: their static variables are cleared and they
        // leave the table, internal functions stay; one pass over the
        // table. Nothing a drop runs here can reach the table: destructors
        // are off since the request's shutdown. php-src stops at the first
        // persistent function (`zend_hash_discard()` past
        // `EG(persistent_functions_count)`); here the pass goes back to
        // the length the previous reset of this VM left the table with.
        // Internal functions leave the table only at startup
        // (`disable_functions`) or together with their own registration
        // (the destructor fiber's), so the first ones are still these.
        let clean = self.clean_functions_len().unwrap_or(0);
        debug_assert!(self
            .functions
            .values()
            .take(clean)
            .all(|f| matches!(f, Func::Builtin(_))));
        if clean != self.functions.len() {
            self.functions.retain_from(clean, |_, f| match f {
                Func::User(u) => {
                    if u.code.was_used() {
                        clear_statics(&u.statics);
                    }
                    false
                }
                Func::Builtin(_) => true,
            });
            crate::func::bump_func_table_version();
            let stamp = (Rc::downgrade(&self.empty_code), self.functions.len());
            CLEAN_FUNCTIONS.with(|c| *c.borrow_mut() = Some(stamp));
        }
        crate::builtins::info::forget_user_functions();

        // 2. Classes: a user class's static properties, constants,
        // defaults and enum cases are cleared and it leaves the table. An
        // internal class stays under its own name only: an alias of one
        // (`class_alias('stdClass', 'foo')`) is the request's, like every
        // entry php-src's `shutdown_executor()` discards past the startup
        // classes. Kept, it would make the next request's `class foo {}`
        // "Cannot redeclare class stdClass".
        let mut dropped = false;
        let clean_lens = self.clean_class_lens();
        if !self.classes_clean() {
            let mut internal_alias_dropped = false;
            // (Internal classes leave the table only as they are registered:
            // the hidden ones.)
            let clean = clean_lens.map_or(0, |(len, _)| len);
            debug_assert!(self
                .classes
                .values()
                .take(clean)
                .all(|c| c.flags & cflags::INTERNAL != 0));
            self.classes.retain_from(clean, |key, c| {
                if c.flags & cflags::INTERNAL != 0 {
                    // The lowercase name is usually the very key (one
                    // pointer compare); the case-insensitive compare is
                    // left for the rest.
                    if *key == c.lc_name || key.as_bytes().eq_ignore_ascii_case(c.name.as_bytes()) {
                        return true;
                    }
                    internal_alias_dropped = true;
                } else {
                    clear_user_class(c);
                }
                dropped = true;
                false
            });
            if internal_alias_dropped {
                self.internal_class_gen += 1;
            }
            let stamp = (Rc::downgrade(&self.empty_code), self.classes.len(), 0);
            CLEAN_CLASSES.with(|c| *c.borrow_mut() = Some(stamp));
        }
        // Then the internal classes' static properties go back to their
        // initial values: after the user classes, as a subclass that does
        // not redeclare a static property shares its parent's cell.
        for c in self.classes.values() {
            reset_internal_class(c);
        }
        // The declaration order lists the table's names: with nothing
        // dropped (a request that declared no class) it still does.
        if dropped || self.class_order.len() != self.classes.len() {
            // A request only appends to the order, so with the table back
            // at the length the last pass left it (the same startup
            // classes), the order's first names are theirs, as they were.
            let n = self.classes.len();
            let kept_whole = clean_lens == Some((n, n))
                && self.class_order.len() >= n
                && n.checked_sub(1).is_none_or(|last| {
                    self.classes
                        .get(&self.class_order[last])
                        .is_some_and(|c| c.flags & cflags::INTERNAL != 0)
                });
            if kept_whole {
                self.class_order.truncate(n);
            } else {
                self.class_order.retain(|name| {
                    self.classes
                        .get(name)
                        .is_some_and(|c| c.flags & cflags::INTERNAL != 0)
                });
            }
        }
        let order_len = self.class_order.len();
        CLEAN_CLASSES.with(|c| {
            if let Some(stamp) = c.borrow_mut().as_mut() {
                stamp.2 = order_len;
            }
        });

        // Clear bound class declarations, units, parsed sources, anonymous counter.
        self.bound_decls.clear();
        self.units.clear();
        crate::include::clear_reused_units();
        // `EG(partial_function_application_cache)`.
        crate::pfa::clear_request_cache();
        self.parsed_sources.borrow_mut().clear();
        self.anon_counter = 0;
        // The linked classes kept for the next requests may be handed out
        // again; those of declarations no cached script holds are dropped.
        crate::classlink::end_request();

        // 3. User constants: remove all user-defined constants.
        for name in std::mem::take(&mut self.user_constants) {
            self.constants.remove(&name);
            self.const_attributes.remove(&name);
            self.const_files.remove(&name);
            self.const_names.remove(&name);
        }
        self.const_deprecation_guard.clear();
        // The constants the compiler substitutes are listed again by the
        // next request (no count of them is this one's); the table stays
        // to be compared with (`Vm::ct_constants`).
        if let Some((key, _)) = &mut self.ct_constants {
            *key = (usize::MAX, usize::MAX);
        }
        *self.const_deprecation_filter.borrow_mut() = (0, Vec::new());

        // 4. Superglobals: fresh symbol table.
        if FAST_SHUTDOWN.with(std::cell::Cell::get) {
            // `fast_shutdown`: the symbol table is not destroyed, its
            // blocks go with the request's heap; the next one's table is
            // made once that heap is gone (`Vm::after_heap_discard`).
            std::mem::forget(std::mem::take(&mut self.globals));
        } else {
            self.globals = php_runtime::HashTable::with_capacity_mixed(64);
        }
        self.request_id = crate::vm::next_request_id();

        // 5. Autoloaders.
        self.autoloaders.clear();
        self.autoloading.clear();
        self.autoload_depths.clear();

        // 6. Error & exception handlers.
        self.error_handlers.clear();
        self.exception_handlers.clear();
        self.in_error_handler = 0;
        self.eg_exception_pending = None;
        self.last_error = None;
        self.last_fatal_error_backtrace = None;
        self.error_msg_html_ready = false;
        self.reporting_oom = false;
        self.oom_returned = false;
        self.request_ending = false;

        // 7. Output buffers.
        self.output = php_support::output::OutputStack::new();
        self.output_handler_threw = false;

        // 8. Headers.
        self.headers_sent = false;
        self.response_mimetype = None;
        self.send_default_content_type = true;
        crate::builtins::headers::reset();

        // 9. INI settings: revert alterations back to server configuration.
        let mut sink: Vec<php_support::Diagnostic> = Vec::new();
        self.ini.deactivate(&mut sink);
        for n in ["error_reporting", "precision", "serialize_precision"] {
            self.sync_ini(n);
        }

        // 10. Handle counter, object store and collector: emptied last
        // (below), once nothing of the request holds an object any more.

        // 11. Extensions and runtime subsystems.
        crate::auto_globals::reset();
        crate::weakref::reset();
        crate::lazy::reset();
        crate::typed_refs::reset();
        crate::builtins::dump::reset();
        crate::interrupt::clear_interrupt();
        crate::object::set_destructors_enabled(true);
        // `zend_init_rsrc_list()`: every request numbers its resources from
        // `Resource id #1` (the request's streams were closed at shutdown).
        php_runtime::Resource::set_next_handle(1);

        // 12. Execution state.
        self.frames.clear();
        crate::include::forget_seen_units();
        crate::zend_execute::drop_spare_symbol_table();
        self.included.clear();
        self.included_set.clear();
        self.attribute_call_sites.clear();
        self.exit_status = 0;
        self.shutdown_functions.clear();
        self.pending_throw = None;
        self.script_path = ZStr::empty();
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
        self.dim_ctx = crate::ext::DimensionCtx::Read;
        self.prop_ctx = crate::ext::PropCtx::Read;
        self.ini_stage = crate::ext::IniStage::Runtime;
        self.request_info = php_sapi::RequestInfo::default();
        self.magic_call_name = None;
        self.main_return = Value::Null;
        self.call_bufs = crate::vm::CallBufs::prewarmed(&self.empty_code);
        self.prop_guards.clear();
        self.observer.release_table();
        self.observer = crate::observer::ObserverState::default();
        self.user_opcode_handlers.clear();
        crate::observer::clear_user_opcodes();
        self.ext = crate::builtins::ExtState::default();
        // What a request in progress holds, as a fresh VM starts it: a
        // throw the tape left for its caller (an out-of-memory error in a
        // shutdown function), the include being opened, a trampoline being
        // entered, a write walk's variable, a resolved callable argument.
        self.tape_throw = None;
        self.bailouts = 0;
        self.including = None;
        self.trampoline_entry = None;
        self.checked_callable = None;
        // Last: an aborted shutdown (a fatal error in a shutdown function)
        // leaves the request's objects to the drops above, which put their
        // handles back on the store's free list. What the request leaked to
        // cycles is freed with it, then the collector starts over
        // (`gc_reset()`), without the roots those releases buffered.
        crate::object::free_object_storage();
        #[cfg(debug_assertions)]
        if !FAST_SHUTDOWN.with(std::cell::Cell::get) {
            crate::object::assert_none_left();
        }
        crate::gc::request_startup(self.ini.get_bool("zend.enable_gc"));
        crate::object::reset_store();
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

    /// The static variables of a method start over with each request, and
    /// what they hold goes with the request that set it: in a class the
    /// script cache keeps, for an inherited method and one of a trait. A
    /// class none of whose methods declares one is not walked
    /// ([`Class::has_method_statics`](crate::class::Class)); the closure
    /// cached for one of its methods still goes with the request.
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
            // Its own method, an inherited one, one of a trait; none.
            let walked = ["p", "k", "u", "q"].map(|c| {
                let class = vm.classes.get(&ZStr::from(c)).expect("declared");
                class.has_method_statics()
            });
            assert_eq!(walked, [true, true, true, false]);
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
            cls.defaults_last.get()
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
            ",
            "req1.php",
        );

        assert!(vm.functions.get(&ZStr::from("test_user_fn")).is_some());
        assert!(vm.classes.get(&ZStr::from("testuserclass")).is_some());
        assert!(vm.constants.get(&ZStr::from("TEST_USER_CONST")).is_some());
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
}
