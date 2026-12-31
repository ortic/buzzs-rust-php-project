// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! The phprust engine: compiler and virtual machine.
//!
//! * [`compiler`] — compiles a `php_parser` AST into op arrays
//!   (`Zend/zend_compile.c`).
//! * [`Vm`] — the interpreter (`Zend/zend_execute.c`): call frames, classes,
//!   objects, exceptions, generators, closures, includes, error reporting
//!   and the builtin function library.
//!
//! The SAPIs (`crates/php-cli`, `crates/php-cli-server`,
//! `crates/php-sapi-apache2`) create a [`Vm`] with [`Vm::with_extensions`],
//! set the command line arguments and run a script with
//! [`Vm::run_script`]. [`Vm::new`] creates the bare VM of the engine's own
//! tests.

// The executor of C's ops tail-calls its handlers in the `preserve_none`
// convention: php-src's TAILCALL VM kind (`zend_execute`, ALIGNING_DATA.md
// step 3).
#![feature(explicit_tail_calls, rust_preserve_none_cc)]
#![allow(incomplete_features)]

pub use php_parser::ast;

mod attrs;
mod auto_globals;
mod builtins;
pub mod bytecode_cache;
mod call;
mod callstats;
pub mod class;
pub mod class_table;
mod classlink;
mod closure;
pub mod compiler;
mod configuration;
pub mod connection;
mod context;
#[allow(dead_code)] // issue #61: filling in, stage by stage
mod decl_builder;
mod direct;
pub use direct::mbstring::{
    all_encodings_cached as mb_all_encodings_cached,
    is_all_encodings_cached as mb_is_all_encodings_cached,
};
mod discard;
mod enums;
mod errors;
mod exceptions;
mod exec;
pub mod ext;
pub mod few;
mod fiber;
mod fun;
pub mod func;
pub mod gc;
mod generator;
mod held;
pub mod include;
pub mod interrupt;
mod iter;
mod kept_cache;
pub mod kept_heap;
mod lazy;
mod lookup_memo;
pub mod name_map;
pub mod object;
mod observer;
mod op_pairs;
pub mod opcode;
mod persistence;
mod pfa;
mod pfa_const_args;
mod place;
mod props;
mod reflection;
pub mod reset;
pub mod resetcell;
pub mod run_time_cache;
mod special;
mod taken;
mod typecheck;
mod typed_refs;
pub mod types;
mod variance;
pub mod vm;
pub mod vm_stack;
mod weakref;
pub mod zend_compile;
pub mod zend_execute;
pub mod zend_op;
pub mod zend_opcode;
pub mod zend_opt;

pub use auto_globals::{AutoGlobalCallback, AUTO_GLOBAL_NAMES};
pub use errors::{ErrorCb, ErrorCbCall};
pub use exec::{hard_memory_limit_exit, oom_pending, set_thread_stack_hint, try_reserve_memory};
#[cfg(debug_assertions)]
pub use persistence::installed_strings_within;
pub use persistence::{
    publish_shared_preload, set_shared_preload, PersistentDeclarations, PreloadInfo, SharedPreload,
};
pub use vm::{ClassLoader, Throw, Vm, VmResult};

use php_runtime::{InternScope, Value, ZArray, ZStr};
use php_support::ini::{Access, IniDirective, IniRegistry, ModifyHandler};
use std::collections::{HashMap, HashSet};
use std::io::Write;

/// The PHP version implemented (php-src master).
pub const PHP_VERSION: &str = "8.7.0-dev";
/// Whether `php-vm` was compiled with Zend Thread Safety (`zts`).
pub const ZTS: bool = cfg!(feature = "zts");
/// The Zend engine version.
pub const ZEND_VERSION: &str = "4.7.0-dev";
/// Extensions reported by `get_loaded_extensions()`.
pub const LOADED_EXTENSIONS: &[&str] = &[
    "Core",
    "date",
    "pcre",
    "random",
    "Reflection",
    "SPL",
    "standard",
    "hash",
];

/// `zend_get_module_version()`: the version of the loaded module `name`
/// (any case), as its `zend_module_entry` gives it. Every bundled module
/// reports `PHP_VERSION` (Core included, `php_module_startup()` sets it)
/// except the three below.
pub(crate) fn module_version(vm: &Vm, name: &str) -> Option<String> {
    let loaded = crate::LOADED_EXTENSIONS
        .iter()
        .copied()
        .chain(vm.loaded_extensions.iter().map(String::as_str))
        .any(|m| m.eq_ignore_ascii_case(name));
    if !loaded {
        return None;
    }
    Some(match name.to_ascii_lowercase().as_str() {
        // DOM_API_VERSION (ext/dom/php_dom.h).
        "dom" => "20031129".to_string(),
        // PHP_MYSQLND_VERSION (ext/mysqlnd/mysqlnd.h).
        "mysqlnd" => format!("mysqlnd {}", crate::PHP_VERSION),
        // PHP_ZEND_TEST_VERSION (ext/zend_test/php_test.h).
        "zend_test" => "0.1.0".to_string(),
        _ => crate::PHP_VERSION.to_string(),
    })
}

/// Room to reserve in the function, class and constant tables before
/// start-up registers into them ([`Vm::new_core`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SymbolRoom {
    pub(crate) functions: usize,
    pub(crate) classes: usize,
    pub(crate) constants: usize,
}

impl SymbolRoom {
    /// What the VM's own builtin groups register (about 600 functions,
    /// 60 classes and 460 constants).
    pub(crate) const BUILTINS: SymbolRoom = SymbolRoom {
        functions: 640,
        classes: 64,
        constants: 480,
    };

    /// The builtins plus `n` extensions: the bundled ones average about
    /// 26 functions, 6 classes and 43 constants each (all 54 together
    /// end with 1 970 functions, 380 classes and 2 788 constants, which
    /// this reserves 4 096, 512 and 4 096 buckets for).
    pub(crate) fn with_extensions(n: usize) -> SymbolRoom {
        let b = SymbolRoom::BUILTINS;
        SymbolRoom {
            functions: b.functions + n * 28,
            classes: b.classes + n * 6,
            constants: b.constants + n * 44,
        }
    }
}

/// Options for creating a VM.
#[derive(Debug, Default, Clone)]
pub struct VmOptions {
    /// `-d name=value` settings (applied after the CLI overrides).
    pub ini: Vec<(String, String)>,
}

/// Directives the VM itself reads that belong to an extension, registered
/// under that extension's name so that a VM without the extension still
/// knows them (`ini_get_all('date')`, `--re`, `ReflectionExtension` list
/// them where C does). Core's and ext/standard's own directives are
/// php-support's `core_directives()` table.
fn extra_directives() -> Vec<IniDirective> {
    let d = |n: &str, v: Option<&str>, h: ModifyHandler, module: &str| {
        IniDirective::new(n, v, Access::ALL, h, module)
    };
    vec![
        // ext/date/php_date.c, the first entry of its PHP_INI_BEGIN.
        d("date.timezone", Some("UTC"), ModifyHandler::None, "date"),
        // ext/mbstring/mbstring.c, the first entry of its PHP_INI_BEGIN.
        d(
            "mbstring.language",
            Some("neutral"),
            ModifyHandler::None,
            "mbstring",
        ),
    ]
}

impl Vm {
    /// Creates a bare VM: PHP's CLI defaults and the given ini settings,
    /// the VM's own builtins, and ext/standard's `count()` and `sizeof()`
    /// with the `COUNT_NORMAL`/`COUNT_RECURSIVE` constants, attributed to
    /// `standard` as the extension's registration attributes them, so
    /// that scripts run without extensions can count arrays.
    ///
    /// The SAPIs use [`Vm::with_extensions`] instead, which does not
    /// register these: there `count()` and `sizeof()` come only from the
    /// extension (php-ext-stdarr) that provides them.
    pub fn new(opts: &VmOptions, stdout: Box<dyn Write>) -> Vm {
        let mut vm = Vm::new_core(opts, stdout, SymbolRoom::BUILTINS);
        builtins::register_bare(&mut vm);
        vm
    }

    /// The VM before any extension registers (what [`Vm::with_extensions`]
    /// starts from): PHP's CLI defaults and the given ini settings, and
    /// the VM's own builtins.
    /// The symbol tables start with `room` for what start-up registers, so
    /// registration never rehashes them.
    pub(crate) fn new_core(opts: &VmOptions, stdout: Box<dyn Write>, room: SymbolRoom) -> Vm {
        // The units another VM of this thread kept are not this one's, nor
        // the closures its partial applications generated, nor the opcodes
        // it gave user handlers (C's `zend_user_opcodes[]` starts as the
        // identity in every process).
        crate::include::clear_reused_units();
        crate::pfa::clear_request_cache();
        crate::observer::clear_user_opcodes();
        let mut config: Vec<(String, Vec<u8>)> = php_support::ini::CLI_OVERRIDES
            .iter()
            .map(|(k, v)| ((*k).to_string(), v.as_bytes().to_vec()))
            .collect();
        for (k, v) in &opts.ini {
            config.push((k.clone(), v.as_bytes().to_vec()));
        }
        let mut sink: Vec<php_support::Diagnostic> = Vec::new();
        let mut ini = IniRegistry::with_core(config.clone(), &mut sink);
        for d in extra_directives() {
            ini.register(d, &mut sink);
        }
        // A new executor (`init_executor()`): a fatal error or the shutdown
        // of an earlier request on this thread disabled destructors.
        object::set_destructors_enabled(true);
        let mut vm = Vm::with_ini(ini, stdout);
        vm.functions.reserve(room.functions);
        vm.classes.reserve(room.classes);
        vm.class_order.reserve(room.classes);
        vm.constants.reserve(room.constants);
        for n in ["error_reporting", "precision", "serialize_precision"] {
            vm.sync_ini(n);
        }
        // A recorded memory_limit violation raises the safe-point flag.
        crate::interrupt::install_memory_limit_hook();
        vm.startup_diagnostics = sink;
        // `zend_interned_strings_init()`: the empty and one-character
        // strings exist before any script runs, so their first use (e.g.
        // `(string) 0`) does not show in `memory_get_usage()` deltas.
        let _ = (ZStr::empty(), ZStr::from_byte(0));
        // `zend_objects_store_init()`: likewise for the object store.
        object::prewarm_store();
        builtins::register_all(&mut vm);
        vm
    }

    /// The executor state before start-up: every field at its initial
    /// value, with the ini registry and the output sink installed.
    fn with_ini(ini: IniRegistry, stdout: Box<dyn Write>) -> Vm {
        let empty_code = opcode::Code::new(opcode::OpArray::default());
        Vm {
            frames: vm::FrameStack::new(),
            main_stack_release: vm::MainStackRelease,
            current_execute_data: std::ptr::null_mut(),
            error_cb: None,
            display_errors_off: false,
            eg_exception: None,
            vm_stack: std::ptr::null_mut(),
            zend_fiber_function: None,
            zend_internal_by_ptr: rustc_hash::FxHashMap::default(),
            method_memo: lookup_memo::LookupMemo::default(),
            prop_memo: lookup_memo::LookupMemo::default(),
            function_memo: lookup_memo::FunctionMemo::default(),
            kept_caches: kept_cache::KeptCaches::default(),
            zend_method_recs: std::cell::RefCell::default(),
            callable_cache: Box::new(std::array::from_fn(|_| {
                zend_execute::CallableByName::default()
            })),
            callable_cache_used: [0; zend_execute::CALLABLE_CACHE / 64],
            zend_bridges: Vec::new(),
            zend_fe_iters: Vec::new(),
            zend_old_base: 0,
            zend_direct_icall_ex: std::ptr::null_mut(),
            fake_scope: None,
            zend_main: std::ptr::null_mut(),
            zend_dim_obj: None,
            zend_gen_threw: None,
            gc_aliases: Vec::new(),
            magic_rec_pool: Vec::new(),
            include_setup: crate::include::IncludeSetup::default(),
            zend_entry_strict: false,
            icall_mirror: (std::ptr::null_mut(), 0, std::ptr::null()),
            zend_bare_icall: vm::BareIcall::NONE,
            cache_epoch: crate::zend_execute::request_epoch(),
            class_exists_memo: crate::zend_execute::ClassExistsMemo::default(),
            written: reset::Written::default(),
            functions: class::NameMap::default(),
            declared: Vec::new(),
            classes: vm::Versioned::default(),
            class_order: vm::Versioned::default(),
            declared_lists: [None, None, None],
            constants: vm::Versioned::default(),
            user_constants: Vec::new(),
            globals: php_runtime::HashTable::with_capacity_mixed(64),
            request_id: vm::next_request_id(),
            ini,
            configuration: None,
            output: php_support::output::OutputStack::new(),
            stdout,
            error_reporting: 30719,
            error_handlers: Vec::new(),
            exception_handlers: Vec::new(),
            included: Vec::new(),
            included_set: name_map::NameSet::default(),
            script_cache: HashMap::default(),
            eval_cache: crate::include::EvalCache::default(),
            eval_asked: None,
            autoloaders: Vec::new(),
            autoloading: Vec::new(),
            attribute_call_sites: Vec::new(),
            exit_status: 0,
            shutdown_functions: Vec::new(),
            last_error: None,
            last_fatal_error_backtrace: None,
            executor_active: true,
            end_usage: 0,
            request_ending: false,
            pending_throw: None,
            server_input_filter_keys: None,
            output_handler_threw: false,
            script_path: ZStr::empty(),
            sapi_script_path: ZStr::empty(),
            primary_script_name: None,
            request_info: php_sapi::RequestInfo::default(),
            argv: Vec::new(),
            bound_decls: crate::builtins::serial::AddrMap::default(),
            units: Vec::new(),
            precision: 14,
            serialize_precision: -1,
            in_shutdown: false,
            in_error_handler: 0,
            eg_exception_pending: None,
            error_msg_html_ready: false,
            reporting_oom: false,
            oom_returned: false,
            ext: builtins::ExtState::default(),
            anon_counter: 0,
            depth: 0,
            once_flags: HashSet::new(),
            tick_functions: Vec::new(),
            interrupt_handlers: Vec::new(),
            tick_hooks: Vec::new(),
            user_ticks: Vec::new(),
            ticks_count: 0,
            fiber_switch_block: 0,
            timeout_seconds: 0,
            headers_sent: false,
            response_mimetype: None,
            send_default_content_type: true,
            response_header_hook: None,
            send_headers_hook: None,
            headers_sent_hook: None,
            sapi_flush_hook: None,
            timer_hook: None,
            rfc1867_callback: None,
            rfc1867_uploaded_files: Vec::new(),
            parse_body_hook: None,
            fibers: Vec::new(),
            loaded_extensions: Vec::new(),
            shutdown_hooks: Vec::new(),
            close_resources_hooks: Vec::new(),
            post_deactivate_hooks: Vec::new(),
            worker_hooks: Vec::new(),
            request_time: current_epoch_secs(),
            unwinding: false,
            bailouts: 0,
            unclean_shutdown: false,
            startup_hooks: Vec::new(),
            startup_bailout: false,
            module_startup_hooks: Vec::new(),
            ini_modify_hooks: std::collections::HashMap::new(),
            module_info: Vec::new(),
            dim_ctx: crate::ext::DimensionCtx::Read,
            prop_ctx: crate::ext::PropCtx::Read,
            ini_stage: crate::ext::IniStage::Runtime,
            magic_call_name: None,
            closure_cls: None,
            generator_cls: None,
            startup_diagnostics: Vec::new(),
            module_diagnostics: Vec::new(),
            log_hook: None,
            main_return: Value::Null,
            native_stack_base: 0,
            native_stack_size: 8 << 20,
            stack_limit_ini: None,
            stack_budget: None,
            stack_overflow_mark: None,
            stack_size_inis: std::cell::Cell::new(None),
            os_thread_stack: std::cell::Cell::new(None),
            method_name_cache: Vec::new(),
            method_name_cache_next: 0,
            refl_classes: Vec::new(),
            attr_filter_class: None,
            call_bufs: crate::vm::CallBufs::prewarmed(),
            output_handler_aliases: std::collections::HashMap::new(),
            output_handler_conflicts: std::collections::HashMap::new(),
            output_handler_hooks: std::collections::HashMap::new(),
            include_opener: None,
            url_openers_only: true,
            including: None,
            trampoline_entry: None,
            checked_callable: None,
            icall_thrown: None,
            source_filter: None,
            source_filter_probe: None,
            script_encoding_provider: None,
            parsed_sources: std::cell::RefCell::new(std::collections::HashMap::new()),
            keep_parse_for_cache: false,
            cache_parse: None,
            internal_fn_gen: 0,
            internal_fn_lookup: std::cell::RefCell::new(None),
            internal_class_gen: 0,
            internal_class_names: std::cell::RefCell::new(None),
            builtin_deprecations: std::collections::HashMap::new(),
            builtin_attributes: std::collections::HashMap::new(),
            builtin_doc_comments: std::collections::HashMap::new(),
            const_deprecation_guard: std::collections::HashSet::new(),
            trampoline_deprecation_raised: false,
            zend_filename_override: None,
            const_attributes: crate::class::NameMap::default(),
            const_files: crate::class::NameMap::default(),
            const_names: crate::class::NameMap::default(),
            deprecated_constants: vm::Versioned::default(),
            const_deprecation_filter: std::cell::RefCell::new(((0, 0), Vec::new())),
            ct_constants: None,
            preloaded_base: crate::reset::PreloadBase::default(),
            compile_no_builtins: false,
            pending_call_dst: None,
            tape_throw: None,
            builtin_deprecation_reported: false,
            empty_code,
            prop_guards: vm::PropGuards::default(),
            observer: crate::observer::ObserverState::default(),
            user_opcode_handlers: Vec::new(),
            linked_guard: crate::classlink::LinkedGuard,
        }
    }

    /// Re-reads cached ini values after a change (a SAPI that alters
    /// entries through [`Vm::ini`] directly calls it too).
    pub fn sync_ini(&mut self, name: &str) {
        match name {
            "error_reporting" => {
                self.error_reporting = match self.ini.get("error_reporting") {
                    Some(v) if !v.is_empty() => std::str::from_utf8(v)
                        .ok()
                        .and_then(|s| s.trim().parse::<i64>().ok())
                        .unwrap_or(0),
                    _ => 30719,
                };
            }
            "precision" => self.precision = self.ini.get_long("precision"),
            "max_execution_time" => {
                let t = self.ini.get_long("max_execution_time");
                self.set_time_limit(t);
            }
            "memory_limit" | "max_memory_limit" => {
                let limit = u64::try_from(self.ini.get_long("memory_limit")).unwrap_or(u64::MAX);
                php_memlimit::current().force_limit(php_memlimit::limit_from_ini(limit));
            }
            "serialize_precision" => {
                self.serialize_precision = self.ini.get_long("serialize_precision");
            }
            _ => {}
        }
    }

    /// Sets `$argv` and `$argc` for a CLI script (the SAPI fills the
    /// superglobals: `$_SERVER`, `$_ENV`, the request arrays).
    pub fn set_cli_args(&mut self, script: &str, args: &[Vec<u8>]) {
        let mut argv = vec![Value::Str(ZStr::from(script))];
        argv.extend(args.iter().map(|a| Value::Str(ZStr::from(a.as_slice()))));
        let argc = i64::try_from(argv.len()).unwrap_or(0);
        let argv_arr = Value::Array(ZArray::from_values(argv));
        let _ = self.globals.symtab_set(ZStr::from(b"argv"), argv_arr);
        let _ = self
            .globals
            .symtab_set(ZStr::from(b"argc"), Value::Int(argc));
        self.script_path = ZStr::from(script);
    }

    /// Request startup: initializes output buffering, runs extension RINIT
    /// startup hooks, and starts memory limit accounting. No unit an
    /// earlier request kept for reuse is reused: its literals were that
    /// request's interned strings.
    pub fn request_startup(&mut self) {
        crate::include::clear_reused_units();
        php_support::output::request_startup(
            self,
            None,
            self.ini.get_long("output_buffering"),
            self.ini.get_bool("implicit_flush"),
        );
        self.activate();
        self.startup_bailout = false;
        // By index, as zend_activate_modules() walks its handlers: a copy
        // of the list was made before a hook could install zend_test's
        // observed heap and freed after, a free its trace reported.
        let mut i = 0;
        while let Some(&hook) = self.startup_hooks.get(i) {
            hook(self);
            if self.startup_bailout {
                break;
            }
            i += 1;
        }
        // memory_limit accounting starts with the request.
        let limit = u64::try_from(self.ini.get_long("memory_limit")).unwrap_or(u64::MAX);
        if php_memlimit::request_start(php_memlimit::limit_from_ini(limit)).is_err() {
            php_memlimit::current().force_limit(Some(php_memlimit::DEFAULT_LIMIT));
        }
    }

    /// The engine's part of `php_request_startup()`, for a SAPI that runs
    /// the other steps itself: the connection status
    /// ([`php_sapi::connection::request_startup`]), `zend_activate()` (the
    /// collector's `gc_reset()`) and the request's execution timer
    /// ([`Vm::request_timer`]).
    pub fn activate(&mut self) {
        // Request-scoped run-time cache entries are stale from here
        // (`zend_activate` clears the run-time cache pointers of the
        // `map_ptr` area). Every SAPI activates each request; not every one
        // goes through `request_startup` (php-server's warm VM does not).
        crate::zend_execute::next_request_epoch();
        self.cache_epoch = crate::zend_execute::request_epoch();
        self.classes.epoch = self.cache_epoch;
        // (What the run-time caches keep of earlier requests.)
        self.kept_caches.activate(self.internal_fn_gen);
        self.forget_functions_of_gone_units();
        self.request_time = current_epoch_secs();
        // `PG(connection_status) = PHP_CONNECTION_NORMAL`.
        php_sapi::connection::request_startup();
        gc::mark_activated();
        // `init_executor`'s `zend_vm_stack_init`: the main VM stack's first
        // page is there before any module's RINIT and before the script
        // compiles, outside the request's count and the observed heap's
        // trace, and a compile's peak lies above it.
        let _ = crate::vm_stack::current();
        self.request_timer();
    }

    /// Notes that class `cls` was made: whatever makes one says so before
    /// an object of it is, for the run-time caches kept over requests
    /// know classes by their addresses.
    pub fn class_made(&self, cls: &std::rc::Rc<crate::class::Class>) {
        self.kept_caches.class_made(cls);
    }

    /// Unix timestamp in seconds when the current request started
    /// (`(time_t)sapi_get_request_time()`).
    #[must_use]
    pub fn request_time(&self) -> i64 {
        self.request_time
    }

    /// Overrides the current request's start timestamp (`sapi_get_request_time`).
    pub fn set_request_time(&mut self, ts: i64) {
        self.request_time = ts;
    }

    /// Request shutdown: runs shutdown functions, destructors, extension
    /// RSHUTDOWN hooks, flushes output buffers, sends headers, and ends memory
    /// limit accounting; returns the exit status.
    pub fn request_shutdown(&mut self, r: Result<(), Throw>) -> i32 {
        self.shutdown(r)
    }

    /// Runs a script and performs request shutdown; returns the exit status.
    ///
    /// When the request's startup fails ([`Vm::startup_bailout`]) no script
    /// runs and the status is 1; the request still shuts down, as `mod_php`'s
    /// does (`php_apache_request_dtor` after a failed
    /// `php_apache_request_ctor`).
    pub fn run_script(&mut self, src: &[u8], path: &str) -> i32 {
        // `zend_interned_strings_activate` .. `zend_interned_strings_deactivate`:
        // the request's script literals go into the request intern table
        // and end with it. Units that outlive the request (the ones
        // registered in [`Vm::units`]) take their literals out of it when
        // they register (`ZStr::permanentize_literals`).
        let scope = InternScope::enter();
        self.request_startup();
        let started = !self.startup_bailout;
        let mut r = Ok(());
        if started {
            self.script_timer();
            let p = ZStr::from(path);
            let prepend = self
                .ini
                .get("auto_prepend_file")
                .map(<[u8]>::to_vec)
                .unwrap_or_default();
            if !prepend.is_empty() {
                r = self.include_file(&php_runtime::message::text(&prepend));
            }
            if r.is_ok() {
                r = self.run_main(src, &p);
            }
            if r.is_ok() {
                let append = self
                    .ini
                    .get("auto_append_file")
                    .map(<[u8]>::to_vec)
                    .unwrap_or_default();
                if !append.is_empty() {
                    r = self.include_file(&php_runtime::message::text(&append));
                }
            }
        }
        let status = self.shutdown(r);
        // SAFETY: nothing reaches a request-interned string after this.
        // Units, functions, classes and their names that do outlive the
        // request had their strings made permanent when they registered;
        // every other holder of an interned handle treats it by its tag,
        // without reading the block, and drops it without dereferencing.
        unsafe { scope.leave() };
        if started {
            status
        } else {
            // `EG(exit_status) = 1` (sapi/cli `do_cli`, "Could not startup.").
            1
        }
    }

    /// Request shutdown: shutdown functions, destructors, output flush.
    pub fn shutdown(&mut self, r: Result<(), Throw>) -> i32 {
        self.request_ending = true;
        let fatal = matches!(r, Err(Throw::Fatal));
        // `oom_after_main_script`: a violation recorded by the last
        // statement is still reported (also one a builtin returned with
        // that no check after its handler has reported).
        if (!fatal || self.oom_returned) && php_memlimit::is_pending() {
            let _ = self.raise_pending_oom();
        }
        // "Call any open observer end handlers that are still open after a
        // zend_bailout" (`php_request_shutdown`).
        self.zend_observer_fcall_end_all(r.as_ref().err());
        self.observer_unwind(0, r.as_ref().err());
        self.frames.clear();
        // What the output of the script's last call left to be raised.
        self.report_pending_throw();
        // A shutdown function may raise its own OOM.
        Vm::clear_pending_oom();
        // The destructors the main script's end queued (C runs them at the
        // release, before `php_call_shutdown_functions`): an exception one
        // throws is reported as uncaught; the shutdown functions run after.
        if object::has_pending_destructors() {
            if let Err(Throw::Exception(e)) = self.run_pending_destructors() {
                let _ = self.uncaught_exception(e);
            }
        }
        // After a fatal error only the objects of that time go without
        // their destructors, here and in the later steps.
        self.survive_bailout();
        // Shutdown functions.
        let mut i = 0;
        while i < self.shutdown_functions.len() {
            let (cb, args) = self.shutdown_functions[i].clone();
            i += 1;
            // `user_shutdown_function_call()` goes through
            // `zend_call_function()`, which marks the call
            // `ZEND_CALL_DYNAMIC` (`get_defined_vars()` refuses it).
            let r = match self.resolve_callable_for_call(&cb) {
                Ok(mut call) => {
                    call.dynamic = true;
                    call.args = args.into_iter().collect();
                    // An internal function's frame, with its arguments, is
                    // the one the code it calls back sees below it
                    // (`#2 [internal function]: session_write_close()`).
                    let icall = match &call.func {
                        crate::func::Func::Builtin(b) if call.scope.is_none() => {
                            // SAFETY: the request's VM stack is live; no
                            // frame runs (`EG(current_execute_data)` null).
                            Some(unsafe {
                                crate::zend_execute::push_internal_call_frame(self, b, &call.args)
                            })
                        }
                        _ => None,
                    };
                    let r = self.call_pending(call);
                    if let Some(c) = icall {
                        // SAFETY: pushed above; the frames its callees
                        // pushed are gone.
                        unsafe { crate::zend_execute::pop_internal_call_frame(self, c) };
                    }
                    r
                }
                Err(e) => Err(e),
            };
            // An allocation over the limit the function left pending (C's
            // allocator raises its fatal error at once; code on C's ops
            // checks for it only at some ops).
            let r = match r {
                Ok(v) if php_memlimit::is_pending() => self.raise_pending_oom().map(|()| v),
                r => r,
            };
            match r {
                Ok(_) => {}
                Err(Throw::Exception(e)) => {
                    if self.uncaught_exception(e).is_err() {
                        break;
                    }
                }
                Err(Throw::Exit) => break,
                Err(Throw::Fatal | Throw::FiberSuspend) => break,
            }
            self.frames.clear();
        }
        // Destructors.
        self.survive_bailout();
        self.in_shutdown = true;
        let _ = self.call_global_destructors();
        self.in_shutdown = false;
        // `php_request_shutdown()`'s order: 3. flush all output buffers
        // (`php_output_end_all()`), 5. the extensions' RSHUTDOWN, 6. shut
        // the output layer down (`php_output_deactivate()`), 10. close the
        // resources (`zend_deactivate()`). A handler a module started
        // (`output_handler=ob_gzhandler`) still has its module's request
        // state when it is flushed.
        php_support::output::end_all(self);
        // (One of a handler that is still marked running is for the next
        // `end_all()` to see.)
        if self.output.status() & php_support::output::status::LOCKED == 0 {
            self.report_pending_throw();
        }
        self.run_shutdown_hooks();
        // Headers go out (and header_register_callback runs) even when the
        // script produced no output, with its streams still open.
        crate::builtins::headers::send_headers(self);
        self.report_pending_throw();
        php_support::output::deactivate(self);
        crate::builtins::headers::forget_output_start();
        self.survive_bailout();
        self.close_resources();
        object::set_destructors_enabled(false);
        self.flush_stdout();
        // `zend_deactivate()`, before anything else of the request goes.
        object::free_native_states();
        self.run_post_deactivate_hooks();
        self.end_usage = php_memlimit::real_usage();
        php_memlimit::request_end();
        // php_request_shutdown(): zend_unset_timeout(), so a long-running
        // worker's timer does not run between requests.
        interrupt::arm_timer(0, 0);
        self.exit_status
    }

    fn call_global_destructors(&mut self) -> Result<(), Throw> {
        // Objects released on the way here (the uncaught exception and its
        // trace, the unwound frames).
        if let Err(e) = self.run_pending_destructors() {
            return self.destructor_error(e);
        }
        // Globals holding the only reference, in reverse order.
        loop {
            let mut limit = usize::MAX;
            let mut removed = false;
            // SAFETY: all script frames have detached before shutdown; any
            // remaining indirect entries are live.
            while let Some((idx, v)) = unsafe { self.globals.symtab_take_sole_object_rev(limit) } {
                limit = idx;
                drop(v);
                removed = true;
                if let Err(e) = self.run_pending_destructors() {
                    return self.destructor_error(e);
                }
            }
            if !removed {
                break;
            }
        }
        // `zend_objects_store_call_destructors`: the remaining objects in
        // handle order, including the ones their destructors create (which
        // take fresh handles at the end of the store meanwhile).
        object::set_handle_no_reuse(true);
        let r = self.call_store_destructors();
        object::set_handle_no_reuse(false);
        r
    }

    fn call_store_destructors(&mut self) -> Result<(), Throw> {
        // The store is not freed here: an object whose destructor dropped
        // its last reference stays allocated (`GC_DELREF`, no release).
        let mut keep = Vec::new();
        let mut i = 0;
        while i < object::store_len() {
            // The object's own handle (`GC_ADDREF(obj)`), not a second
            // `Rc`: `$this` in the destructor is identical (`===`, the
            // recursion guards of `var_dump`) to the other references.
            let slot = object::live_obj_at(i);
            i += 1;
            let Some(o) = slot else {
                continue;
            };
            let d = object::data(&o);
            if d.flags.get() & object::oflags::DESTRUCTED != 0 || !d.class.has_destructor() {
                continue;
            }
            d.flags.set(d.flags.get() | object::oflags::DESTRUCTED);
            if let Err(e) = self.call_destructor(&o) {
                return self.destructor_error(e);
            }
            // `GC_DELREF` without the release: the handle `o` took
            // (`GC_ADDREF(obj)` around `dtor_obj`, the only extra count
            // the destructor sees) is held until the loop is done, so an
            // object whose destructor dropped its last reference is not
            // freed by it.
            keep.push(o);
            if let Err(e) = self.run_pending_destructors() {
                return self.destructor_error(e);
            }
        }
        Ok(())
    }

    fn destructor_error(&mut self, e: Throw) -> Result<(), Throw> {
        match e {
            Throw::Exception(ex) => {
                let _ = self.uncaught_exception(ex);
                object::set_destructors_enabled(false);
                Err(Throw::Fatal)
            }
            other => Err(other),
        }
    }

    /// Checks file syntax with default settings (legacy embedding convenience).
    /// Configured hosts, including CLI lint, use [`Self::parse_source`] instead.
    pub fn lint(src: &[u8]) -> Result<(), (String, u32, bool)> {
        let opts = php_parser::ParseOptions {
            skip_shebang: true,
            ..Default::default()
        };
        match php_parser::parse(src, &opts) {
            Ok(_) => Ok(()),
            Err(e) => Err((e.message, e.line, e.kind == php_parser::ErrorKind::Parse)),
        }
    }
}

/// Core constants usable in INI values before any extension starts
/// (`zend_register_standard_constants`).
fn startup_ini_constant(name: &[u8]) -> Option<Vec<u8>> {
    let v: i64 = match name {
        b"E_ERROR" => 1,
        b"E_WARNING" => 2,
        b"E_PARSE" => 4,
        b"E_NOTICE" => 8,
        b"E_CORE_ERROR" => 16,
        b"E_CORE_WARNING" => 32,
        b"E_COMPILE_ERROR" => 64,
        b"E_COMPILE_WARNING" => 128,
        b"E_USER_ERROR" => 256,
        b"E_USER_WARNING" => 512,
        b"E_USER_NOTICE" => 1024,
        b"E_STRICT" => 2048,
        b"E_RECOVERABLE_ERROR" => 4096,
        b"E_DEPRECATED" => 8192,
        b"E_USER_DEPRECATED" => 16384,
        b"E_ALL" => 30719,
        b"PHP_INT_MAX" => i64::MAX,
        b"PHP_INT_SIZE" => 8,
        _ => return None,
    };
    Some(v.to_string().into_bytes())
}

struct DefineCollector(Vec<(String, String)>);

impl php_support::ini::IniParserCallback for DefineCollector {
    fn section(&mut self, _name: &[u8]) {}
    fn entry(&mut self, key: &[u8], value: Option<php_support::ini::IniScalar>) {
        let v = value.map(|v| v.to_bytes()).unwrap_or_default();
        self.0.push((
            php_runtime::message::text(key).into_owned(),
            php_runtime::message::text(&v).into_owned(),
        ));
    }
    /// `name[offset]=value` keeps its offset in the name (`ary[a]`) for
    /// the SAPI's configuration hash (`ZEND_INI_PARSER_POP_ENTRY`).
    fn pop_entry(&mut self, key: &[u8], value: php_support::ini::IniScalar, offset: &[u8]) {
        let mut name = key.to_vec();
        name.push(b'[');
        name.extend_from_slice(offset);
        name.push(b']');
        self.entry(&name, Some(value));
    }
}

/// The CLI's `-d name=value` (`php_cli.c`): a value starting with a
/// character that is neither alphanumeric nor a quote is quoted, then the
/// line is parsed as INI (comments, constants such as `E_ALL`,
/// expressions, quoting).
pub fn parse_cli_define(arg: &[u8]) -> Vec<(String, String)> {
    let mut line = Vec::with_capacity(arg.len() + 4);
    if let Some(p) = arg.iter().position(|&c| c == b'=') {
        let val = &arg[p + 1..];
        match val.first() {
            Some(&c) if !c.is_ascii_alphanumeric() && c != b'"' && c != b'\'' => {
                line.extend_from_slice(&arg[..=p]);
                line.push(b'"');
                line.extend_from_slice(val);
                line.push(b'"');
            }
            _ => line.extend_from_slice(arg),
        }
    } else {
        line.extend_from_slice(arg);
        line.extend_from_slice(b"=1");
    }
    line.push(b'\n');
    let mut hooks = php_support::ini::FnHooks {
        constant: startup_ini_constant,
        variable: |n: &[u8]| {
            std::env::var_os(<std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(n))
                .map(std::os::unix::ffi::OsStringExt::into_vec)
        },
    };
    let mut out = DefineCollector(Vec::new());
    let _ = php_support::ini::parse_ini(
        &line,
        "Unknown",
        php_support::ini::ScannerMode::Normal,
        &mut hooks,
        &mut out,
    );
    out.0
}

/// Current Unix timestamp in seconds (`(time_t)time(NULL)`).
fn current_epoch_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_secs()).ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod cli_define_tests {
    use super::parse_cli_define;

    fn one(s: &str) -> (String, String) {
        parse_cli_define(s.as_bytes())
            .into_iter()
            .next()
            .unwrap_or_default()
    }

    #[test]
    fn defines() {
        assert_eq!(
            one("error_reporting=E_ALL"),
            ("error_reporting".into(), "30719".into())
        );
        assert_eq!(
            one("date.timezone=UTC;"),
            ("date.timezone".into(), "UTC".into())
        );
        assert_eq!(one("display_errors"), ("display_errors".into(), "1".into()));
        assert_eq!(one("x=\"a b\""), ("x".into(), "a b".into()));
        assert_eq!(
            one("error_reporting=E_ALL & ~E_DEPRECATED"),
            ("error_reporting".into(), "22527".into())
        );
        assert_eq!(one("ary[a]=1"), ("ary[a]".into(), "1".into()));
        assert_eq!(one("ary[]=x"), ("ary[]".into(), "x".into()));
    }
}
