// Derived from php-src ext/opcache/zend_accelerator_module.c, ext/opcache/ZendAccelerator.c.
//   Copyright © The PHP Group and Contributors.
//   Authors: Andi Gutmans <andi@php.net>
//            Zeev Suraski <zeev@php.net>
//            Stanislav Malyshev <stas@zend.com>
//            Dmitry Stogov <dmitry@php.net>
// Rust port: Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// SPDX-License-Identifier: BSD-3-Clause
//! `ext/opcache` for the FerricPHP VM: binds the `php-opcache` library
//! through the `php_vm::ext` extension API.
//!
//! ref: `ext/opcache/zend_accelerator_module.c`, ext/opcache/ZendAccelerator.c,
//! ext/opcache/opcache.stub.php

pub mod preload;

use php_opcache::blacklist::Blacklist;
use php_opcache::file_cache;
use php_opcache::shm::{self, Added, LogEvent, RestartReason, SharedScript, Shm, StartupError};
use php_opcache::PreloadStats;
pub use php_opcache::{JitBuffer, JitConfig, JitTraceInfo, JitTraceTracker};
use php_runtime::Kind;
use php_runtime::{Value, ZArray, ZStr};
use php_support::ini::{Access, IniDirective, ModifyHandler};
use php_vm::bytecode_cache::body::{Bodies, Place};
use php_vm::compiler::CompiledUnit;
use php_vm::ext::{Args, Extension, InfoItem, ModuleBuilder, Throw, VmResult};
use php_vm::include::{CompileOutcome, QuickInclude};
use php_vm::zend_opcode::Blocks;
use php_vm::Vm;
use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

/// Process-wide shared memory segment (`zend_shared_alloc_startup`), mapped
/// once at module startup (`MINIT` / `process_startup`) and shared by every
/// forked child and every thread.
static SHM: OnceLock<Shm> = OnceLock::new();

/// `accel_startup_ok`: opcache started cleanly (SHM mapped, or
/// `file_cache_only` enabled).
static ACCEL_STARTUP_OK: AtomicBool = AtomicBool::new(false);

/// `file_cache_only`: running without SHM, using only `opcache.file_cache`.
static FILE_CACHE_ONLY: AtomicBool = AtomicBool::new(false);

thread_local! {
    /// `accel_blacklist`, loaded once per process/thread from
    /// `opcache.blacklist_filename`.
    static BLACKLIST: RefCell<Option<(String, Rc<Blacklist>)>> = const { RefCell::new(None) };
    /// `JIT_G(enabled)`: decided at startup.
    static JIT_ENABLED: Cell<bool> = const { Cell::new(true) };
    /// The request turned `opcache.enable` off.
    static ENABLE_TURNED_OFF: Cell<bool> = const { Cell::new(false) };
    /// Per-thread / per-request opcache globals (`ZCG`).
    static ZCG: RefCell<ThreadGlobals> = RefCell::new(ThreadGlobals::default());
}

/// The hasher of [`ThreadGlobals::local_units`]: its keys are script ids
/// the segment hands out, not request data, so one multiply spreads them
/// (`SipHash` cost ~120 instructions an include).
#[derive(Default, Clone, Copy)]
struct IdHasher(u64);

impl std::hash::Hasher for IdHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0 ^ u64::from(b)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        }
    }

    fn write_u64(&mut self, id: u64) {
        self.0 = id.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }
}

/// A compiled unit this thread keeps.
struct LocalUnit {
    unit: Rc<CompiledUnit>,
    /// Whether a source filter leaves the file alone (`Some(true)`), once
    /// asked: it goes by the path.
    unfiltered: Cell<Option<bool>>,
    /// The request it was made in ([`ThreadGlobals::requests`]).
    made: u64,
}

impl LocalUnit {
    fn new(unit: &Rc<CompiledUnit>, made: u64) -> Self {
        LocalUnit {
            unit: unit.clone(),
            unfiltered: Cell::new(None),
            made,
        }
    }
}

/// Per-thread / per-request opcache state (`zend_accel_globals`).
#[derive(Default)]
struct ThreadGlobals {
    /// `ZCG(accelerator_enabled)` for the current request.
    accelerator_enabled: bool,
    /// `ZCG(counted)`: whether this request holds the SHM byte-1 read lock.
    counted: bool,
    /// Whether this thread may have strings of the segment that a restart
    /// gives up ([`forget_segment_strings`]).
    knows_strings: bool,
    /// `ZCG(request_time)`: `(time_t)sapi_get_request_time()`.
    request_time: i64,
    /// `ZCG(last_restart_time)`: last SHM restart observed by this thread.
    last_restart_time: i64,
    /// `ZCG(root_hash)`: inode of `/` when `opcache.validate_root=1`.
    root_hash: u64,
    /// `ZCG(pcre_reseted)`.
    pcre_reseted: bool,
    /// Process/thread-local compiled units keyed by `SharedScript::id`
    /// (until O6 moves compiled bytecode into SHM).
    local_units: HashMap<u64, LocalUnit, std::hash::BuildHasherDefault<IdHasher>>,
    /// The scripts this request compiled and stored: what it does not use of
    /// them is left to the segment when it ends ([`leave_unasked`]).
    compiled: Vec<(Bodies, Place)>,
    /// Preload statistics (until O7 moves preload into SHM).
    preload_stats: Option<PreloadStats>,
    /// Accounting-only JIT buffer (until O8 moves JIT into SHM).
    jit_buffer: Option<JitBuffer>,
    /// Relative key computed by `opcache_resolve_hook` for the current
    /// include, consumed by `opcache_precompiled_hook` or
    /// `opcache_compile_hook`.
    pending_key: Option<(ZStr, Vec<u8>)>,
    /// `ZCG(cache_persistent_script)`: the address of the script
    /// `opcache_resolve_hook` just found (0 for none), which the include's
    /// load takes instead of looking its path up again. Set only while
    /// `counted`: the read lock keeps the segment from being reset, so the
    /// address stays good until the request ends (a file included already
    /// leaves it set, for a later include to find).
    cache_script: usize,
    /// Script whose lookup `opcache_precompiled_hook` just missed, with its
    /// modification time taken before the VM read the file.
    lookup_missed: Option<(ZStr, Option<i64>)>,
    /// A script that hit in SHM (cached by another process) but is not yet
    /// in `local_units`: compiled locally without counting a miss or
    /// re-adding to SHM.
    hydrate_hit: Option<(ZStr, u64)>,
    /// What [`opcache_quick_include`] answered before.
    quick: QuickSlots,
    /// [`Shm::changes`] and `root_hash` as `quick` was filled under.
    quick_tag: Option<(u64, u64)>,
    /// [`Shm::changes`] when `local_units` were last compared with the
    /// segment ([`forget_replaced_units`]).
    units_as_of: u64,
    /// The literal arrays there were ([`php_runtime::kept_array_bytes`]) when
    /// a unit was first dropped since the last restart: from then on some are
    /// of no script any more ([`arrays_are_wasted`]).
    first_drop: Option<usize>,
    /// The number of this request of the thread with the cache.
    requests: u64,
    /// How many literal arrays there were ([`php_runtime::kept_array_count`])
    /// when it began.
    arrays_before: usize,
}

/// The files [`opcache_quick_include`] answered for, by the name asked for.
///
/// The slots are in the order the files were first included in, not where
/// their hashes put them: a page includes much the same files in the same
/// order every time, so the slot after the one asked for is most likely the
/// next one, and what including that file reads can be asked for ahead
/// ([`QuickSlots::prefetch_after`]). Each of these lines is cold, and one
/// leads to the other.
#[derive(Default)]
struct QuickSlots {
    slots: Vec<QuickSlot>,
    /// Open addressing by the low bits of a name's key ([`QuickSlots::key`]),
    /// at most half full, a power of two long: a slot's number plus one,
    /// below the key's top 16 bits; 0 is free.
    index: Vec<u32>,
}

/// The most [`QuickSlots`] (their numbers have 16 bits); it starts again
/// when they are used up.
const QUICK_SLOTS: usize = 1 << 14;

/// A file included by [`opcache_quick_include`], under the name it was
/// asked for by: all that including it again needs to find, in one cache
/// line, where the way through the segment's hash table (head, entry, key),
/// `local_units` and the unit's code to its path takes ten.
#[repr(C, align(64))]
struct QuickSlot {
    /// The name; one of its own unless the string is there for good.
    name: ZStr,
    /// The script the segment has for `name`.
    script: &'static SharedScript,
    /// This thread's unit of `script`, which no source filter rewrites and
    /// which has no anonymous classes.
    unit: Rc<CompiledUnit>,
    /// The file's own path (the unit's), and its hash.
    path: ZStr,
    path_hash: u64,
    /// [`CompiledUnit::read_next`]; null until it is known.
    ahead: Cell<[*const u8; 3]>,
}

const _: () = assert!(size_of::<QuickSlot>() == 64);

impl QuickSlots {
    fn clear(&mut self) {
        self.slots.clear();
        self.index.clear();
    }

    /// What a slot's name is found by. A string there for good, a literal of
    /// an autoloader's class map say, goes by its address, which is no
    /// other's: the string itself, which nothing else may have read for long,
    /// is left alone. A counted one goes by its hash.
    #[inline]
    fn key(name: &ZStr) -> u64 {
        if name.is_counted() {
            name.hash_value()
        } else {
            (name.identity().0 as u64)
                .wrapping_mul(0x9e37_79b9_7f4a_7c15)
                .rotate_left(32)
        }
    }

    /// The part of a name's key that is kept in the index.
    fn tag(key: u64) -> u32 {
        (key >> 32) as u32 & 0xffff_0000
    }

    /// The number of the slot for `name`.
    #[inline]
    fn find(&self, name: &ZStr) -> Option<usize> {
        self.find_by(Self::key(name), name).or_else(|| {
            // (A string interned for the request, which a slot has as one of
            // its own.)
            (!name.is_counted()).then(|| self.find_by(name.hash_value(), name))?
        })
    }

    /// The number of the slot for `name` among those of this key.
    #[inline]
    #[allow(clippy::cast_possible_truncation)] // the low bits are meant
    fn find_by(&self, key: u64, name: &ZStr) -> Option<usize> {
        let mask = self.index.len().checked_sub(1)?;
        let mut at = key as usize & mask;
        loop {
            // (Always there; an entry is free, so this ends.)
            let e = *self.index.get(at)?;
            if e == 0 {
                return None;
            }
            if e & 0xffff_0000 == Self::tag(key) {
                let i = (e & 0xffff) as usize - 1;
                let s = self.slots.get(i)?;
                if ZStr::ptr_eq(&s.name, name) || s.name == *name {
                    return Some(i);
                }
            }
            at = (at + 1) & mask;
        }
    }

    /// Keeps `slot`, in the place of one of the same name.
    fn keep(&mut self, slot: QuickSlot) {
        if let Some(i) = self.find(&slot.name) {
            self.slots[i] = slot;
            return;
        }
        if self.slots.len() == QUICK_SLOTS {
            self.clear();
        }
        self.slots.push(slot);
        if self.slots.len() * 2 > self.index.len() {
            let len = (self.index.len() * 2).max(1024);
            self.index.clear();
            self.index.resize(len, 0);
            for i in 0..self.slots.len() {
                self.list(i);
            }
        } else {
            self.list(self.slots.len() - 1);
        }
    }

    /// Lists the slot `i` in the index, which has room.
    #[allow(clippy::cast_possible_truncation)] // as in `find`; `QUICK_SLOTS`
    fn list(&mut self, i: usize) {
        let key = Self::key(&self.slots[i].name);
        let mask = self.index.len() - 1;
        let mut at = key as usize & mask;
        while self.index[at] != 0 {
            at = (at + 1) & mask;
        }
        self.index[at] = Self::tag(key) | (i as u32 + 1);
    }

    /// Asks for what including the file of the slot after `i` reads, and
    /// for the slot after that one.
    #[inline]
    fn prefetch_after(&self, i: usize) {
        use php_runtime::hint::prefetch;
        if let Some(next) = self.slots.get(i + 1) {
            prefetch(next.script);
            prefetch(Rc::as_ptr(&next.unit));
            for line in next.ahead.get() {
                prefetch(line);
            }
            prefetch(self.slots.as_ptr().wrapping_add(i + 2));
        }
    }
}

impl ThreadGlobals {
    /// Keeps `unit` as this thread's of the script `id`.
    fn keep_unit(&mut self, id: u64, unit: &Rc<CompiledUnit>) {
        let old = self
            .local_units
            .insert(id, LocalUnit::new(unit, self.requests));
        if old.is_some() {
            self.clear_quick();
        }
    }

    /// Forgets what [`opcache_quick_include`] answered.
    fn clear_quick(&mut self) {
        self.quick_tag = None;
        php_vm::include::beyond_request(|| self.quick.clear());
    }

    /// Keeps `slot`, found while the segment was at `tag`. (The caller
    /// runs it in `beyond_request`, which does not nest.)
    fn keep_quick(&mut self, tag: (u64, u64), slot: QuickSlot) {
        if self.quick_tag != Some(tag) {
            self.quick.clear();
            self.quick_tag = Some(tag);
        }
        self.quick.keep(slot);
    }
}

/// Current Unix timestamp in seconds (`zend_accel_get_time()`).
fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_secs()).ok())
        .unwrap_or(0)
}

/// `accel_blacklist`: loaded once from `opcache.blacklist_filename`
/// (`zend_accel_blacklist_load()` at startup, which logs what it cannot
/// load); `None` when the directive is empty.
fn blacklist(vm: &mut Vm) -> Option<Rc<Blacklist>> {
    let pattern = get_ini_string(vm, "opcache.blacklist_filename");
    blacklist_from(vm, &pattern)
}

/// [`blacklist`] for the `opcache.blacklist_filename` value `pattern`.
fn blacklist_from(vm: &mut Vm, pattern: &str) -> Option<Rc<Blacklist>> {
    if pattern.is_empty() {
        return None;
    }
    let loaded = BLACKLIST.with(|b| {
        b.borrow()
            .as_ref()
            .filter(|(p, _)| *p == pattern)
            .map(|(_, l)| l.clone())
    });
    if loaded.is_some() {
        return loaded;
    }
    let list = Rc::new(Blacklist::load(pattern));
    for warning in &list.warnings {
        vm_accel_log(vm, AccelLog::Warning, warning);
    }
    BLACKLIST.with(|b| *b.borrow_mut() = Some((pattern.to_owned(), list.clone())));
    Some(list)
}

/// The `opcache` extension.
#[derive(Debug, Clone, Copy, Default)]
pub struct Opcache;

impl Extension for Opcache {
    fn name(&self) -> &'static str {
        "Zend OPcache"
    }

    /// `accel_startup` in the parent of a pre-forking server (`php -S`):
    /// maps the shared segment before workers fork so every worker shares
    /// scripts, counters, invalidations and restarts. `php -S` is a web
    /// SAPI, so `opcache.enable_cli` does not apply.
    fn process_startup(&self, ini: &[(String, String)]) {
        let get_str = |name: &str, default: &str| -> String {
            ini.iter()
                .rev()
                .find(|(k, _)| k == name)
                .map_or_else(|| default.to_owned(), |(_, v)| v.clone())
        };
        let get_bool = |name: &str, default: bool| -> bool {
            ini.iter()
                .rev()
                .find(|(k, _)| k == name)
                .map_or(default, |(_, v)| {
                    php_support::ini::quantity::parse_bool(v.as_bytes())
                })
        };
        let get_long = |name: &str, default: i64| -> i64 {
            ini.iter()
                .rev()
                .find(|(k, _)| k == name)
                .and_then(|(_, v)| v.trim().parse::<i64>().ok())
                .unwrap_or(default)
        };
        // The INIs php-src reads with `atoi()` (see [`ini_atoi`]).
        let get_atoi = |name: &str, default: i64| -> i64 {
            ini.iter()
                .rev()
                .find(|(k, _)| k == name)
                .map_or(default, |(_, v)| i64::from(php_support::atoi(v.as_bytes())))
        };
        if !get_bool("opcache.enable", true) {
            return;
        }
        let verbosity = get_long("opcache.log_verbosity_level", 1);
        let error_log = get_str("opcache.error_log", "");
        let file_cache = get_str("opcache.file_cache", "");
        if get_bool("opcache.file_cache_read_only", false) && file_cache.is_empty() {
            accel_log(
                verbosity,
                &error_log,
                AccelLog::Fatal,
                "opcache.file_cache_read_only is set without a proper setting of opcache.file_cache",
            );
            std::process::exit(254);
        }
        if get_bool("opcache.file_cache_only", false) {
            if file_cache.is_empty() {
                accel_log(
                    verbosity,
                    &error_log,
                    AccelLog::Fatal,
                    "opcache.file_cache_only is set without a proper setting of opcache.file_cache",
                );
                std::process::exit(254);
            }
            FILE_CACHE_ONLY.store(true, Ordering::Release);
            ACCEL_STARTUP_OK.store(true, Ordering::Release);
            return;
        }
        let mut mem_mb = get_atoi("opcache.memory_consumption", 128);
        if mem_mb < 8 {
            mem_mb = 128;
        }
        let mut interned = get_long("opcache.interned_strings_buffer", 8);
        if !(0..=32767).contains(&interned) {
            interned = 8;
        }
        let mut files = get_atoi("opcache.max_accelerated_files", 16229);
        if !(200..=1_000_000).contains(&files) {
            files = 16229;
        }
        let lockfile_path = get_str("opcache.lockfile_path", "/tmp");
        let cfg = shm::Config {
            memory_consumption: usize::try_from(mem_mb).unwrap_or(128) * 1024 * 1024,
            interned_strings_buffer: usize::try_from(interned).unwrap_or(8),
            max_accelerated_files: usize::try_from(files).unwrap_or(16229),
            lockfile_path,
        };
        if SHM.get().is_none() {
            match Shm::startup(&cfg, now_secs()) {
                Ok(shm) => {
                    set_segment(shm, get_long("opcache.protect_memory", 0) != 0);
                    ACCEL_STARTUP_OK.store(true, Ordering::Release);
                }
                Err(e) => {
                    accel_log(
                        verbosity,
                        &error_log,
                        AccelLog::Fatal,
                        &startup_error_message(&e, cfg.memory_consumption),
                    );
                    std::process::exit(254);
                }
            }
        }
    }

    fn register(&self, module: &mut ModuleBuilder<'_>) {
        // Register INI directives and lifecycle hooks
        register_ini(module);
        module.on_request_startup(opcache_request_startup);
        module.on_post_deactivate(opcache_post_deactivate);

        // Includes of deleted files served from the cache (`validate_timestamps=0`).
        Vm::set_cached_include_hook(opcache_cached_include);

        // Register functions
        module
            .function_static("opcache_reset(): bool", opcache_reset)
            .function_static(
                "opcache_get_status(bool $include_scripts = true): array|false",
                opcache_get_status,
            )
            .function_static(
                "opcache_compile_file(string $filename): bool",
                opcache_compile_file,
            )
            .function_static(
                "opcache_invalidate(string $filename, bool $force = false): bool",
                opcache_invalidate,
            )
            .function_static(
                "opcache_jit_blacklist(Closure $closure): void",
                opcache_jit_blacklist,
            )
            .function_static(
                "opcache_get_configuration(): array|false",
                opcache_get_configuration,
            )
            .function_static(
                "opcache_is_script_cached(string $filename): bool",
                opcache_is_script_cached,
            )
            .function_static(
                "opcache_is_script_cached_in_file_cache(string $filename): bool",
                opcache_is_script_cached_in_file_cache,
            );

        module.info(module_info);

        // Install compile, precompiled and key-resolution hooks
        Vm::set_compile_hook(opcache_compile_hook);
        Vm::set_precompiled_hook(opcache_precompiled_hook);
        Vm::set_precompiled_resolve_hook(opcache_resolve_hook);
        Vm::set_quick_include_hook(opcache_quick_include);
    }
}

/// The levels of `zend_accel_error()` (`zend_accelerator_debug.h`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AccelLog {
    /// `ACCEL_LOG_FATAL`.
    Fatal = 0,
    /// `ACCEL_LOG_ERROR`.
    Error = 1,
    /// `ACCEL_LOG_WARNING`.
    Warning = 2,
    /// `ACCEL_LOG_INFO`.
    Info = 3,
    /// `ACCEL_LOG_DEBUG`.
    Debug = 4,
}

/// `zend_accel_error()` (`zend_accelerator_debug.c`): when
/// `opcache.log_verbosity_level` (`verbosity`) admits `kind`, writes
/// "<asctime> (<pid>): <Kind> <message>" and a newline to
/// `opcache.error_log` (`error_log`; stderr when empty or "stderr", or
/// when the file cannot be opened).
pub fn accel_log(verbosity: i64, error_log: &str, kind: AccelLog, message: &str) {
    use std::io::Write as _;
    if kind as i64 > verbosity {
        return;
    }
    let now = now_secs();
    let label = match kind {
        AccelLog::Fatal => "Fatal Error",
        AccelLog::Error => "Error",
        AccelLog::Warning => "Warning",
        AccelLog::Info => "Message",
        AccelLog::Debug => "Debug",
    };
    let line = format!(
        "{} ({}): {label} {message}\n",
        format_ctime(now),
        std::process::id()
    );
    if !error_log.is_empty() && error_log != "stderr" {
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(error_log)
        {
            let _ = f.write_all(line.as_bytes());
            return;
        }
    }
    let mut stderr = std::io::stderr();
    let _ = stderr.write_all(line.as_bytes());
    let _ = stderr.flush();
}

/// [`accel_log`] with the request's `opcache.log_verbosity_level` and
/// `opcache.error_log`. The script's output so far goes out first, as
/// php-src's CLI writes it unbuffered.
fn vm_accel_log(vm: &mut Vm, kind: AccelLog, message: &str) {
    let verbosity = vm.ini_long("opcache.log_verbosity_level");
    if kind as i64 > verbosity {
        return;
    }
    vm.flush_stdout();
    accel_log(
        verbosity,
        &get_ini_string(vm, "opcache.error_log"),
        kind,
        message,
    );
}

/// Translates [`shm::LogEvent`] to `zend_accel_error` lines.
fn log_shm_event(vm: &mut Vm, event: LogEvent<'_>) {
    match event {
        LogEvent::HashFull => vm_accel_log(vm, AccelLog::Debug, "No more entries in hash table!"),
        LogEvent::OutOfMemory { size, free } => accel_log_warning(
            vm,
            &format!("Not enough free shared space to allocate {size} bytes ({free} bytes free)"),
        ),
        LogEvent::Cached(path) => vm_accel_log(
            vm,
            AccelLog::Info,
            &format!("Cached script '{}'", String::from_utf8_lossy(path)),
        ),
        LogEvent::AddedKey(key) => vm_accel_log(
            vm,
            AccelLog::Info,
            &format!("Added key '{}'", String::from_utf8_lossy(key)),
        ),
        LogEvent::RestartScheduled(reason) => vm_accel_log(
            vm,
            AccelLog::Debug,
            &format!("Restart Scheduled! Reason: {}", reason.text()),
        ),
        LogEvent::Restarting => vm_accel_log(vm, AccelLog::Debug, "Restarting!"),
        LogEvent::Warning(msg) => accel_log_warning(vm, msg),
        LogEvent::Debug(msg) => vm_accel_log(vm, AccelLog::Debug, msg),
        // The caller leaves the request's startup (`shm::Bailout`).
        LogEvent::Error(msg) => vm_accel_log(vm, AccelLog::Error, msg),
    }
}

/// `zend_accel_error_noreturn(ACCEL_LOG_FATAL, ...)`: logged when
/// `opcache.log_verbosity_level` admits fatal errors, and the process
/// exits with status 254 (-2) whether logged or not.
fn accel_fatal(vm: &Vm, message: &str) -> ! {
    accel_log(
        vm.ini_long("opcache.log_verbosity_level"),
        &get_ini_string(vm, "opcache.error_log"),
        AccelLog::Fatal,
        message,
    );
    std::process::exit(254);
}

fn accel_log_warning(vm: &mut Vm, message: &str) {
    vm_accel_log(vm, AccelLog::Warning, message);
}

fn startup_error_message(e: &StartupError, mem_bytes: usize) -> String {
    match e {
        StartupError::InternedStrings(size) => format!(
            "Insufficient shared memory for interned strings buffer! (tried to allocate {size} bytes)"
        ),
        StartupError::Hash => "Insufficient shared memory!".to_owned(),
        StartupError::Map(err) => {
            format!("Unable to allocate shared memory segment of {mem_bytes} bytes: mmap: {err}")
        }
        StartupError::Lock(err) => err.clone(),
    }
}

/// `max_wasted_percentage` as a fraction (0.01..=0.50), as
/// `OnUpdateMaxWastedPercentage` stores it in `ZCG(accel_directives)`.
fn max_wasted_fraction(vm: &Vm) -> f64 {
    // `OnUpdateMaxWastedPercentage`: `atoi()`, then `/ 100.0`.
    #[allow(clippy::cast_precision_loss)] // 1..=50 after the startup check
    let raw = ini_atoi(vm, "opcache.max_wasted_percentage") as f64;
    raw / 100.0
}

/// An INI php-src's handler reads with C `atoi()`
/// (`opcache.memory_consumption`, `opcache.max_accelerated_files`,
/// `opcache.max_wasted_percentage`): leading digits only, so a quantity
/// suffix is ignored (`256M` is 256 megabytes, not 256M of them).
fn ini_atoi(vm: &Vm, name: &str) -> i64 {
    vm.ini_string(name)
        .map_or(0, |v| i64::from(php_support::atoi(&v)))
}

/// The startup-stage checks of opcache's INI handlers and `accel_startup`
/// (`zend_accel_init_shm`). Runs at module startup (`MINIT`), before any
/// request or `pcntl_fork()`.
fn check_startup_ini(vm: &mut Vm) {
    // Module startup is the process's: another VM of it, on whatever thread,
    // does not warn again.
    static CHECKED: AtomicBool = AtomicBool::new(false);
    let first = !CHECKED.swap(true, Ordering::Relaxed);
    let warn = |vm: &mut Vm, message: &str| {
        if first {
            accel_log_warning(vm, message);
        }
    };
    /// `MAX_INTERNED_STRINGS_BUFFER_SIZE` on 64-bit builds.
    const MAX_INTERNED_STRINGS_BUFFER_SIZE: i64 = 32767;
    /// `MIN_ACCEL_FILES` / `MAX_ACCEL_FILES`.
    const MIN_ACCEL_FILES: i64 = 200;
    const MAX_ACCEL_FILES: i64 = 1_000_000;
    /// The sizes `OnUpdateMaxAcceleratedFiles` accepts without a warning
    /// (the primes of `zend_accel_hash`).
    const ACCEL_FILES_PRIMES: [i64; 13] = [
        223, 463, 983, 1979, 3907, 7963, 16229, 32531, 65407, 130_987, 262_237, 524_521, 1_048_793,
    ];
    if ini_atoi(vm, "opcache.memory_consumption") < 8 {
        warn(
            vm,
            "opcache.memory_consumption is set below the required 8MB.\n",
        );
        vm.ini.reset_to_default("opcache.memory_consumption");
    }
    let size = vm.ini_long("opcache.interned_strings_buffer");
    if size < 0 {
        warn(
            vm,
            &format!(
                "opcache.interned_strings_buffer must be greater than or equal to 0, {size} given.\n"
            ),
        );
    } else if size > MAX_INTERNED_STRINGS_BUFFER_SIZE {
        warn(
            vm,
            &format!(
                "opcache.interned_strings_buffer must be less than or equal to {MAX_INTERNED_STRINGS_BUFFER_SIZE}, {size} given.\n"
            ),
        );
    }
    if !(0..=MAX_INTERNED_STRINGS_BUFFER_SIZE).contains(&size) {
        vm.ini.reset_to_default("opcache.interned_strings_buffer");
    }
    let files = ini_atoi(vm, "opcache.max_accelerated_files");
    if files < MIN_ACCEL_FILES {
        warn(
            vm,
            &format!(
                "opcache.max_accelerated_files is set below the required minimum ({MIN_ACCEL_FILES}).\n"
            ),
        );
    } else if files > MAX_ACCEL_FILES {
        warn(
            vm,
            &format!("opcache.max_accelerated_files is set above the limit ({MAX_ACCEL_FILES}).\n"),
        );
    } else if !ACCEL_FILES_PRIMES.contains(&files) {
        // The size is kept; master only advises one of its hash primes.
        warn(
            vm,
            "opcache.max_accelerated_files should be a value in {223, 463, 983, 1979, 3907, 7963, 16229, 32531, 65407, 130987, 262237, 524521, 1048793}.\n",
        );
    }
    if !(MIN_ACCEL_FILES..=MAX_ACCEL_FILES).contains(&files) {
        vm.ini.reset_to_default("opcache.max_accelerated_files");
    }
    let wasted = ini_atoi(vm, "opcache.max_wasted_percentage");
    if wasted <= 0 || wasted > 50 {
        warn(
            vm,
            "opcache.max_wasted_percentage must be set between 1 and 50.\n",
        );
        vm.ini.reset_to_default("opcache.max_wasted_percentage");
    }
    if !first {
        return;
    }
    init_startup_shm(vm);
    let mut jit = jit_enabled_at_startup(vm);
    if jit && is_opcache_enabled(vm) && vm.ini_bool("zend_test.replace_zend_execute_ex") {
        let headers_sent = vm.headers_sent;
        let _ = vm.error_at(
            2,
            "JIT is incompatible with third party extensions that override zend_execute_ex(). JIT disabled.",
            &ZStr::from("Unknown"),
            0,
        );
        vm.headers_sent = headers_sent;
        jit = false;
    }
    JIT_ENABLED.with(|c| c.set(jit));
}

/// `accel_new_interned_string` hook for `php_runtime::string`: interns
/// strings into opcache's shared interned-strings buffer while opcache is
/// active for this request.
fn shm_intern_hook(hash: u64, bytes: &[u8]) -> Option<*mut u8> {
    let accel_enabled = ZCG.with(|g| g.borrow().accelerator_enabled);
    if !accel_enabled || FILE_CACHE_ONLY.load(Ordering::Acquire) {
        return None;
    }
    let shm = SHM.get()?;
    if shm.restart_in_progress() {
        return None;
    }
    let mut noop = |_: LogEvent<'_>| {};
    shm.intern_string(hash, bytes, &mut noop)
}

/// Copies this process's permanent startup strings into SHM
/// (`accel_copy_permanent_strings`), saves the state for restarts, and
/// installs `shm_intern_hook`.
fn init_shm_interned_strings(shm: &Shm) {
    if shm.interned_buffer_size() == 0 {
        return;
    }
    let mut noop = |_: LogEvent<'_>| {};
    for (hash, bytes) in php_runtime::string::permanent_interned_strings() {
        let _ = shm.intern_string(hash, &bytes, &mut noop);
    }
    shm.save_interned_strings_state();
    php_runtime::string::set_shm_intern_hook(Some(shm_intern_hook));
    // (A thread's strings go when it ends; the main one ends with the process.)
    #[cfg(target_os = "linux")]
    // SAFETY: both only ask.
    if unsafe { libc::gettid() == libc::getpid() } {
        let _ = STARTUP_STRINGS.set(php_runtime::string::permanent_string_addresses());
    }
}

/// Where the permanent strings of the main thread are that were there when the
/// segment was made: every process that has the segment was forked after that,
/// or is this one.
static STARTUP_STRINGS: OnceLock<Vec<usize>> = OnceLock::new();

/// Makes `shm` the segment of this process and of those it forks.
fn set_segment(shm: Shm, protect: bool) {
    if protect {
        shm.protect();
    }
    let _ = SHM.set(shm);
    share_preload();
    php_vm::bytecode_cache::body::set_forked_hook(|pid| {
        if let Some(shm) = SHM.get().filter(|_| counted()) {
            shm.forked(pid);
        }
    });
}

/// Lets what one process or thread preloads be read by others from the
/// segment, which is there from now on.
fn share_preload() {
    php_vm::set_shared_preload(php_vm::SharedPreload {
        load: shared_preload_load,
        publish: shared_preload_publish,
    });
}

/// `accel_startup` / `zend_accel_init_shm`: validates file-cache directives
/// and maps the shared segment once per process.
fn init_startup_shm(vm: &Vm) {
    if !is_opcache_enabled(vm) {
        return;
    }
    if vm.ini_bool("opcache.file_cache_read_only")
        && get_ini_string(vm, "opcache.file_cache").is_empty()
    {
        accel_fatal(
            vm,
            "opcache.file_cache_read_only is set without a proper setting of opcache.file_cache",
        );
    }
    if vm.ini_bool("opcache.file_cache_only") {
        if get_ini_string(vm, "opcache.file_cache").is_empty() {
            accel_fatal(
                vm,
                "opcache.file_cache_only is set without a proper setting of opcache.file_cache",
            );
        }
        FILE_CACHE_ONLY.store(true, Ordering::Release);
        ACCEL_STARTUP_OK.store(true, Ordering::Release);
        return;
    }
    if let Some(shm) = SHM.get() {
        if shm.interned_buffer_size() > 0 {
            php_runtime::string::set_shm_intern_hook(Some(shm_intern_hook));
        }
        ACCEL_STARTUP_OK.store(true, Ordering::Release);
        return;
    }
    let mem_mb = usize::try_from(ini_atoi(vm, "opcache.memory_consumption")).unwrap_or(128);
    let interned = usize::try_from(vm.ini_long("opcache.interned_strings_buffer")).unwrap_or(8);
    let files = usize::try_from(ini_atoi(vm, "opcache.max_accelerated_files")).unwrap_or(16229);
    let cfg = shm::Config {
        memory_consumption: mem_mb.saturating_mul(1024 * 1024),
        interned_strings_buffer: interned,
        max_accelerated_files: files,
        lockfile_path: get_ini_string(vm, "opcache.lockfile_path"),
    };
    match Shm::startup(&cfg, now_secs()) {
        Ok(shm) => {
            init_shm_interned_strings(&shm);
            set_segment(shm, vm.ini_bool("opcache.protect_memory"));
            ACCEL_STARTUP_OK.store(true, Ordering::Release);
        }
        Err(e) => {
            accel_fatal(vm, &startup_error_message(&e, cfg.memory_consumption));
        }
    }
}

/// `ZEND_RINIT_FUNCTION(zend_accelerator)` (`ZendAccelerator.c:3024`):
/// captures `ZCG(request_time)`, performs any pending SHM restart when no
/// other thread or process is a reader, makes the request a reader of the
/// segment (the only place where one starts to use it) unless the cache is
/// disabled or a restart is pending, and cleans local caches after a
/// restart.
fn opcache_request_startup(vm: &mut Vm) {
    let request_time = vm.request_time();
    ZCG.with(|g| {
        let mut g = g.borrow_mut();
        g.request_time = request_time;
        g.pending_key = None;
        g.cache_script = 0;
        g.lookup_missed = None;
        g.hydrate_hit = None;
        // (Nothing is here unless a request had no end.)
        g.compiled.clear();
    });

    php_vm::kept_heap::keep_scripts_apart(false);
    let dirs = Directives::current(vm);
    if dirs.enable {
        ENABLE_TURNED_OFF.set(false);
    }
    if !ACCEL_STARTUP_OK.load(Ordering::Acquire) || !dirs.enable || !dirs.for_sapi {
        ZCG.with(|g| g.borrow_mut().accelerator_enabled = false);
        forget_segment_strings(vm);
        return;
    }
    if FILE_CACHE_ONLY.load(Ordering::Acquire) {
        ZCG.with(|g| {
            let mut g = g.borrow_mut();
            g.accelerator_enabled = false;
            // (Every request reads its scripts again, and drops them.)
            g.first_drop = Some(0);
        });
        php_vm::kept_heap::keep_scripts_apart(true);
        if arrays_are_wasted() {
            give_up_scripts(vm, false);
        }
        return;
    }
    let Some(shm) = SHM.get() else {
        ZCG.with(|g| g.borrow_mut().accelerator_enabled = false);
        return;
    };

    let root_hash = if dirs.validate_root {
        std::fs::metadata("/").map_or(0, |m| m.ino())
    } else {
        0
    };
    let stuck = ZCG.with(|g| {
        let mut g = g.borrow_mut();
        g.root_hash = root_hash;
        std::mem::replace(&mut g.counted, false)
    });
    if stuck {
        accel_log_warning(vm, &stuck_count_message());
        shm.reader_leave();
    }

    let force_timeout = dirs.force_restart_timeout;
    let restarted = shm.restart_if_pending(request_time, now_secs(), force_timeout, &mut |ev| {
        log_shm_event(vm, ev);
    });
    if restarted.is_err() {
        // `ACCEL_LOG_ERROR` (a reader past `opcache.force_restart_timeout`
        // that could not be ended): `zend_bailout()` out of the request's
        // startup.
        ZCG.with(|g| g.borrow_mut().accelerator_enabled = false);
        vm.startup_bailout = true;
        return;
    }

    // Readers drain for a pending restart, even one that a killed process
    // left with the cache enabled.
    let mut accel_enabled = shm.accelerator_enabled() && !shm.restart_pending();
    if accel_enabled {
        if !shm.reader_enter(&mut |ev| log_shm_event(vm, ev)) {
            accel_enabled = false;
        } else if shm.restart_pending() {
            // A restart may have been killed while this request waited for
            // the reader lock.
            shm.reader_leave();
            accel_enabled = false;
        } else {
            ZCG.with(|g| {
                let mut g = g.borrow_mut();
                g.counted = true;
                // SHM-backed keys may be added to the PCRE cache again.
                g.pcre_reseted = false;
            });
        }
    }
    let shm_last_restart = shm.last_restart_time();
    let restarted = ZCG.with(|g| g.borrow().last_restart_time) != shm_last_restart;
    #[cfg(all(debug_assertions, target_os = "linux"))]
    let hidden = restarted.then(|| shm.hide_given_up());
    if !accel_enabled || restarted {
        forget_segment_strings(vm);
    }
    let mut clean_realpath = false;
    ZCG.with(|g| {
        let mut g = g.borrow_mut();
        g.accelerator_enabled = accel_enabled;
        g.knows_strings = accel_enabled;
        if accel_enabled && restarted {
            g.last_restart_time = shm_last_restart;
            g.pcre_reseted = false;
            clean_realpath = true;
        } else if !accel_enabled && !g.pcre_reseted {
            g.pcre_reseted = true;
        }
    });
    if accel_enabled {
        php_vm::kept_heap::keep_scripts_apart(true);
        if clean_realpath {
            // (All units go, not only those of scripts another one took the
            // place of: their names lay in the segment, which has other
            // strings there by now.)
            ZCG.with(|g| g.borrow_mut().units_as_of = shm.changes());
            give_up_scripts(vm, false);
        } else {
            forget_replaced_units(shm);
            if arrays_are_wasted() {
                give_up_scripts(vm, true);
            }
        }
        ZCG.with(|g| {
            let mut g = g.borrow_mut();
            g.requests += 1;
            g.arrays_before = php_runtime::kept_array_count();
        });
    }
    #[cfg(all(debug_assertions, target_os = "linux"))]
    drop(hidden);
    if clean_realpath {
        php_streams::vcwd::cache_clean();
    }
}

/// Gives up what the thread keeps of the segment's scripts: after a restart,
/// or as [`arrays_are_wasted`]. Then those the last request made stay
/// (`but_last`): the new version of the file whose old ones are the waste is
/// one of them, and reading it back would cost what compiling it did.
fn give_up_scripts(vm: &mut Vm, but_last: bool) {
    let but_since = but_last.then(|| ZCG.with(|g| g.borrow().arrays_before));
    vm.give_up_scripts(but_since, || {
        let units = ZCG.with(|g| {
            let mut g = g.borrow_mut();
            g.clear_quick();
            g.first_drop = None;
            if !but_last {
                return std::mem::take(&mut g.local_units);
            }
            let last = g.requests;
            g.local_units.extract_if(|_, l| l.made != last).collect()
        });
        drop(units);
    });
}

/// Drops the units of scripts another one took the place of (a changed
/// file's): nothing finds them any more.
fn forget_replaced_units(shm: &Shm) {
    ZCG.with(|g| {
        let mut g = g.borrow_mut();
        let changes = shm.changes();
        if g.units_as_of == changes {
            return;
        }
        g.units_as_of = changes;
        let (before, root_hash) = (g.local_units.len(), g.root_hash);
        let arrays = php_runtime::kept_array_bytes();
        g.clear_quick();
        g.local_units.retain(|id, l| {
            let path = &l.unit.main.code.filename;
            shm.find_hashed(path.as_bytes(), path.hash_value(), root_hash)
                .is_some_and(|s| s.id == *id)
        });
        if g.local_units.len() != before {
            g.first_drop.get_or_insert(arrays);
        }
    });
}

/// Says that the unit made since there were `arrays` bytes of literal arrays
/// is not kept: they are of no script when the request is over
/// ([`arrays_are_wasted`]).
fn drops_a_unit(arrays: usize) {
    ZCG.with(|g| {
        g.borrow_mut().first_drop.get_or_insert(arrays);
    });
}

/// Whether so many of the literal arrays may be of scripts that are gone that
/// all scripts are to be given up and read again. (The arrays are not
/// counted: only then can they be freed. `opcache.max_wasted_percentage` does
/// the same for the segment.) Between two times the arrays grow by half of
/// what there was, and by 4 MiB.
fn arrays_are_wasted() -> bool {
    ZCG.with(|g| g.borrow().first_drop).is_some_and(|then| {
        php_runtime::kept_array_bytes().saturating_sub(then) > (then / 2).max(4 << 20)
    })
}

/// `accel_post_deactivate` (`ZendAccelerator.c:3206`): releases the
/// per-request SHM byte-1 read lock and turns `ZCG(accelerator_enabled)`
/// off until the next RINIT. After the other modules' shutdown and the
/// `header_register_callback()`: a session's save handler is code of the
/// request too, whose functions may still have to be read from the segment.
fn opcache_post_deactivate(vm: &mut Vm) {
    leave_unasked(vm);
    let was_counted = ZCG.with(|g| {
        let mut g = g.borrow_mut();
        g.pending_key = None;
        g.cache_script = 0;
        g.lookup_missed = None;
        g.hydrate_hit = None;
        g.accelerator_enabled = false;
        std::mem::replace(&mut g.counted, false)
    });
    if was_counted {
        if let Some(shm) = SHM.get() {
            // `accel_interned_strings_save_state()` at the end of
            // `accel_preload()`: a restart keeps what was preloaded, so also
            // the strings compiled into it. (Before the lock is given up:
            // no other process's restart comes between. What preloading
            // still interns after this is the process's own.)
            if Vm::is_preloading() && shm.interned_buffer_size() > 0 {
                shm.save_interned_strings_state();
            }
            shm.reader_leave();
        }
    }
}

/// Leaves the functions of the scripts this request compiled to the segment
/// that it did not use, as a process that found the scripts there has them
/// (`cache_script_in_shared_memory` frees the compiler's copy). Not sooner:
/// reading back those it uses cost a tenth of a request that compiles an
/// application.
fn leave_unasked(vm: &Vm) {
    let compiled = ZCG.with(|g| std::mem::take(&mut g.borrow_mut().compiled));
    // (A child of `pcntl_fork()` is no reader of the segment. The CLI's
    // process ends with its script.)
    if compiled.is_empty() || !counted() || vm.sapi_is_cli() {
        return;
    }
    for (bodies, place) in compiled {
        // SAFETY: the place of the image `store_shm_payload` encoded and
        // stored, as `unit_from_shm_payload` has it.
        unsafe { bodies.leave_unasked(place) };
    }
}

/// Forgets the segment's strings a restart gives up wherever a string is
/// known by its address: that may be another string's by now. For the first
/// request after a restart, and for one that is no reader of the segment: a
/// restart does not wait for it (the strings are looked up under
/// `ZCG(counted)` in `ZendAccelerator.c`).
fn forget_segment_strings(vm: &mut Vm) {
    if !ZCG.with(|g| std::mem::take(&mut g.borrow_mut().knows_strings)) {
        return;
    }
    // Before another process can restart the cache: the functions of the
    // units may lie in the segment.
    give_up_scripts(vm, false);
    php_runtime::string::forget_shm_string_addresses();
    php_runtime::array::clear_in_array_side_index();
    #[cfg(debug_assertions)]
    if let Some(shm) = SHM.get() {
        let (start, end) = shm.interned_volatile_addr_range();
        assert_eq!(
            php_vm::installed_strings_within(start..end),
            [""; 0],
            "preloaded code has strings a restart overwrites"
        );
    }
    vm.forget_name_addresses();
}

/// `ZCG(counted)`: whether this request is a reader of the segment. A
/// request becomes one only at its startup (`accel_reader_enter`), so this
/// is also what `accelerator_shm_read_lock()` answers: a request that was
/// not admitted there does not start to use the segment later
/// (`accel_activate_add()` fails).
fn counted() -> bool {
    ZCG.with(|g| g.borrow().counted)
}

/// The warning for a request that starts while its thread still counts as
/// a reader of the segment.
fn stuck_count_message() -> String {
    #[cfg(feature = "zts")]
    {
        format!("Stuck count for thread id {}", shm::thread_id())
    }
    #[cfg(not(feature = "zts"))]
    {
        format!("Stuck count for pid {}", std::process::id())
    }
}

/// `JIT_G(enabled)` after start-up: `zend_jit_config` on the configured
/// `opcache.jit`, then `accel_post_startup` turns it off without a JIT
/// buffer or in file-cache-only mode (when opcache starts at all).
fn jit_enabled_at_startup(vm: &Vm) -> bool {
    let configured = JitConfig::parse(&get_ini_string(vm, "opcache.jit")).is_ok_and(|c| c.enabled);
    if !configured || !is_opcache_enabled(vm) {
        return configured;
    }
    let raw_buf = vm.ini_string("opcache.jit_buffer_size").unwrap_or_default();
    let (buffer_size, _) = php_support::ini::parse_quantity(&raw_buf);
    buffer_size > 0 && !vm.ini_bool("opcache.file_cache_only")
}

/// `OnUpdateJit` (`zend_jit_config`): at run time the JIT mode can change
/// only while the JIT is enabled.
fn on_update_jit(vm: &mut Vm, _value: &[u8]) -> VmResult<bool> {
    use php_vm::ext::IniStage;
    if matches!(
        vm.ini_modify_stage(),
        IniStage::Deactivate | IniStage::Shutdown
    ) {
        return Ok(true);
    }
    if !JIT_ENABLED.with(Cell::get) {
        vm.raise(
            2,
            "Cannot change opcache.jit setting at run-time (JIT is disabled)",
        )?;
        return Ok(false);
    }
    // (`JIT_G(enabled)` stays: "disable" clears it at startup only.)
    Ok(true)
}

/// `OnEnable` (`zend_accelerator_module.c`): at run time opcache may only be
/// disabled; enabling it again warns and is rejected, unless it is already
/// on (a no-op).
fn on_update_enable(vm: &mut Vm, value: &[u8]) -> VmResult<bool> {
    use php_vm::ext::IniStage;
    let want_enable = php_support::ini::quantity::parse_bool(value);
    let stage = vm.ini_modify_stage();
    if matches!(stage, IniStage::Deactivate | IniStage::Shutdown) {
        ENABLE_TURNED_OFF.set(false);
        return Ok(true);
    }
    if !want_enable {
        ENABLE_TURNED_OFF.set(true);
        ZCG.with(|g| g.borrow_mut().accelerator_enabled = false);
        return Ok(true);
    }
    // (`ini_restore()` has the restored value in place already.)
    if vm.ini_bool("opcache.enable") && !(stage == IniStage::Restore && ENABLE_TURNED_OFF.get()) {
        return Ok(true);
    }
    if stage == IniStage::Activate {
        let fpm = vm
            .constants
            .get(&ZStr::from("PHP_SAPI"))
            .is_some_and(|v| matches!(v.kind(), Kind::Str(s) if s.as_bytes() == b"fpm-fcgi"));
        accel_log_warning(
            vm,
            if fpm {
                "Zend OPcache can't be temporarily enabled. Are you using php_admin_value[opcache.enable]=1 in an individual pool's configuration?"
            } else {
                "Zend OPcache can't be temporarily enabled (it may be only disabled until the end of request)"
            },
        );
        return Ok(false);
    }
    vm.raise(
        2,
        "Zend OPcache can't be temporarily enabled (it may be only disabled until the end of request)",
    )?;
    Ok(false)
}

fn register_ini(m: &mut ModuleBuilder<'_>) {
    // (Under the module's name: `ini_get_all()`, `ReflectionExtension` and
    // [`Directives::own`] find them by it.)
    let d = |name: &'static str, val: Option<&'static str>, acc: Access, handler: ModifyHandler| {
        IniDirective::new(name, val, acc, handler, "Zend OPcache")
    };

    m.ini_on_modify("opcache.enable", on_update_enable);
    m.ini_on_modify("opcache.jit", on_update_jit);
    m.on_module_startup(check_startup_ini);
    m.ini(d(
        "opcache.enable",
        Some("1"),
        Access::ALL,
        ModifyHandler::Bool,
    ))
    .ini(d(
        "opcache.enable_cli",
        Some("0"),
        Access::SYSTEM,
        ModifyHandler::Bool,
    ))
    .ini(d(
        "opcache.use_cwd",
        Some("1"),
        Access::SYSTEM,
        ModifyHandler::Bool,
    ))
    .ini(d(
        "opcache.validate_timestamps",
        Some("1"),
        Access::ALL,
        ModifyHandler::Bool,
    ))
    .ini(d(
        "opcache.validate_permission",
        Some("0"),
        Access::SYSTEM,
        ModifyHandler::Bool,
    ))
    .ini(d(
        "opcache.validate_root",
        Some("0"),
        Access::SYSTEM,
        ModifyHandler::Bool,
    ))
    .ini(d(
        "opcache.dups_fix",
        Some("0"),
        Access::ALL,
        ModifyHandler::Bool,
    ))
    .ini(d(
        "opcache.revalidate_path",
        Some("0"),
        Access::ALL,
        ModifyHandler::Bool,
    ))
    .ini(d(
        "opcache.log_verbosity_level",
        Some("1"),
        Access::SYSTEM,
        ModifyHandler::Long,
    ))
    .ini(d(
        "opcache.memory_consumption",
        Some("128"),
        Access::SYSTEM,
        // `atoi()` in php-src\'s handler: no quantity parsing (`ini_atoi`).
        ModifyHandler::None,
    ))
    .ini(d(
        "opcache.interned_strings_buffer",
        Some("8"),
        Access::SYSTEM,
        ModifyHandler::Long,
    ))
    .ini(d(
        "opcache.max_accelerated_files",
        Some("16229"),
        Access::SYSTEM,
        // `atoi()` in php-src\'s handler: no quantity parsing (`ini_atoi`).
        ModifyHandler::None,
    ))
    .ini(d(
        "opcache.max_wasted_percentage",
        Some("5"),
        Access::SYSTEM,
        ModifyHandler::Real,
    ))
    .ini(d(
        "opcache.force_restart_timeout",
        Some("180"),
        Access::SYSTEM,
        ModifyHandler::Long,
    ))
    .ini(d(
        "opcache.revalidate_freq",
        Some("2"),
        Access::ALL,
        ModifyHandler::Long,
    ))
    .ini(d(
        "opcache.preferred_memory_model",
        None,
        Access::SYSTEM,
        ModifyHandler::None,
    ))
    .ini(d(
        "opcache.blacklist_filename",
        None,
        Access::SYSTEM,
        ModifyHandler::None,
    ))
    .ini(d(
        "opcache.max_file_size",
        Some("0"),
        Access::ALL,
        ModifyHandler::Long,
    ))
    .ini(d(
        "opcache.error_log",
        None,
        Access::SYSTEM,
        ModifyHandler::None,
    ))
    .ini(d(
        "opcache.protect_memory",
        Some("0"),
        Access::SYSTEM,
        ModifyHandler::Bool,
    ))
    .ini(d(
        "opcache.save_comments",
        Some("1"),
        Access::SYSTEM,
        ModifyHandler::Bool,
    ))
    .ini(d(
        "opcache.record_warnings",
        Some("0"),
        Access::SYSTEM,
        ModifyHandler::Bool,
    ))
    .ini(d(
        "opcache.enable_file_override",
        Some("0"),
        Access::SYSTEM,
        ModifyHandler::Bool,
    ))
    .ini(d(
        "opcache.optimization_level",
        Some("0x7FFEBFFF"),
        Access::SYSTEM,
        ModifyHandler::Long,
    ))
    .ini(d(
        "opcache.lockfile_path",
        Some("/tmp"),
        Access::SYSTEM,
        ModifyHandler::None,
    ))
    .ini(d(
        "opcache.file_cache",
        None,
        Access::SYSTEM,
        ModifyHandler::None,
    ))
    .ini(d(
        "opcache.file_cache_read_only",
        Some("0"),
        Access::SYSTEM,
        ModifyHandler::Bool,
    ))
    .ini(d(
        "opcache.file_cache_only",
        Some("0"),
        Access::SYSTEM,
        ModifyHandler::Bool,
    ))
    .ini(d(
        "opcache.file_cache_consistency_checks",
        Some("1"),
        Access::SYSTEM,
        ModifyHandler::Bool,
    ))
    .ini(d(
        "opcache.file_update_protection",
        Some("2"),
        Access::ALL,
        ModifyHandler::Long,
    ))
    .ini(d(
        "opcache.opt_debug_level",
        Some("0"),
        Access::SYSTEM,
        ModifyHandler::Long,
    ))
    .ini(d(
        "opcache.restrict_api",
        None,
        Access::SYSTEM,
        ModifyHandler::None,
    ))
    .ini(d(
        "opcache.huge_code_pages",
        Some("0"),
        Access::SYSTEM,
        ModifyHandler::Bool,
    ))
    .ini(d(
        "opcache.preload",
        None,
        Access::SYSTEM,
        ModifyHandler::None,
    ))
    .ini(d(
        "opcache.preload_user",
        None,
        Access::SYSTEM,
        ModifyHandler::None,
    ))
    .ini(d(
        "opcache.jit",
        Some("disable"),
        Access::ALL,
        ModifyHandler::None,
    ))
    .ini(d(
        "opcache.jit_buffer_size",
        Some("0"),
        Access::SYSTEM,
        ModifyHandler::None,
    ))
    .ini(d(
        "opcache.jit_debug",
        Some("0"),
        Access::ALL,
        ModifyHandler::Long,
    ))
    .ini(d(
        "opcache.jit_bisect_limit",
        Some("0"),
        Access::ALL,
        ModifyHandler::Long,
    ))
    .ini(d(
        "opcache.jit_blacklist_root_trace",
        Some("16"),
        Access::ALL,
        ModifyHandler::Long,
    ))
    .ini(d(
        "opcache.jit_blacklist_side_trace",
        Some("8"),
        Access::ALL,
        ModifyHandler::Long,
    ))
    .ini(d(
        "opcache.jit_hot_func",
        Some("127"),
        Access::ALL,
        ModifyHandler::Long,
    ))
    .ini(d(
        "opcache.jit_hot_loop",
        Some("64"),
        Access::ALL,
        ModifyHandler::Long,
    ))
    .ini(d(
        "opcache.jit_hot_return",
        Some("8"),
        Access::ALL,
        ModifyHandler::Long,
    ))
    .ini(d(
        "opcache.jit_hot_side_exit",
        Some("8"),
        Access::ALL,
        ModifyHandler::Long,
    ))
    .ini(d(
        "opcache.jit_max_exit_counters",
        Some("8192"),
        Access::ALL,
        ModifyHandler::Long,
    ))
    .ini(d(
        "opcache.jit_max_loop_unrolls",
        Some("8"),
        Access::ALL,
        ModifyHandler::Long,
    ))
    .ini(d(
        "opcache.jit_max_polymorphic_calls",
        Some("2"),
        Access::ALL,
        ModifyHandler::Long,
    ))
    .ini(d(
        "opcache.jit_max_recursive_calls",
        Some("2"),
        Access::ALL,
        ModifyHandler::Long,
    ))
    .ini(d(
        "opcache.jit_max_recursive_returns",
        Some("2"),
        Access::ALL,
        ModifyHandler::Long,
    ))
    .ini(d(
        "opcache.jit_max_root_traces",
        Some("1024"),
        Access::ALL,
        ModifyHandler::Long,
    ))
    .ini(d(
        "opcache.jit_max_side_traces",
        Some("128"),
        Access::ALL,
        ModifyHandler::Long,
    ))
    .ini(d(
        "opcache.jit_prof_threshold",
        Some("0.005"),
        Access::ALL,
        ModifyHandler::Real,
    ))
    .ini(d(
        "opcache.jit_max_trace_length",
        Some("1024"),
        Access::ALL,
        ModifyHandler::Long,
    ));
}

/// `zend_finalize_system_id` for the file cache.
fn ensure_system_id(vm: &Vm) {
    if file_cache::system_id_is_final() {
        return;
    }
    let format = php_vm::bytecode_cache::format_id();
    let names = vm
        .functions
        .iter()
        .filter(|(_, f)| matches!(f, php_vm::func::Func::Builtin(_)))
        .map(|(name, _)| name.as_bytes())
        .chain(std::iter::once(format.as_bytes()));
    file_cache::set_system_id(file_cache::compute_system_id(names));
}

/// `opcache.enable_cli` for the CLI and phpdbg, always on for the web SAPIs.
fn enabled_for_sapi(vm: &Vm) -> bool {
    vm.ini_bool("opcache.enable_cli") || !vm.sapi_is_cli()
}

fn is_opcache_enabled(vm: &Vm) -> bool {
    vm.ini_bool("opcache.enable") && enabled_for_sapi(vm)
}

fn get_ini_string(vm: &Vm, name: &str) -> String {
    vm.ini_string(name)
        .map(|v| String::from_utf8_lossy(&v).into_owned())
        .unwrap_or_default()
}

/// `validate_api_restriction()` (`zend_accelerator_module.c:62`).
fn validate_api_restriction(vm: &mut Vm) -> VmResult<bool> {
    let restrict = get_ini_string(vm, "opcache.restrict_api");
    if restrict.is_empty() {
        return Ok(true);
    }
    let path = vm
        .request_info
        .path_translated
        .as_deref()
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| vm.script_path.as_bytes());
    if path.starts_with(restrict.as_bytes()) {
        return Ok(true);
    }
    vm.raise(
        2,
        "Zend OPcache API is restricted by \"restrict_api\" configuration directive",
    )?;
    Ok(false)
}

fn format_ctime(ts: i64) -> String {
    let sec_per_day = 86400i64;
    let mut day = ts.div_euclid(sec_per_day);
    let sec_of_day = ts.rem_euclid(sec_per_day);
    let hour = sec_of_day / 3600;
    let min = (sec_of_day % 3600) / 60;
    let sec = sec_of_day % 60;
    let wday = (day + 4).rem_euclid(7) as usize;
    let wdays = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];

    day += 719468;
    let era = if day >= 0 { day } else { day - 146_096 } / 146_097;
    let doe = (day - era * 146_097) as u32;
    let yoe = (doe - doe / 1020 + doe / 1461 - doe / 146_096) / 365;
    let y = i64::from(yoe) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    let months = [
        "", "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    format!(
        "{} {} {:2} {:02}:{:02}:{:02} {}",
        wdays[wday], months[m as usize], d, hour, min, sec, y
    )
}

fn format_iso8601_utc(ts: i64) -> String {
    let sec_per_day = 86400i64;
    let mut day = ts.div_euclid(sec_per_day);
    let sec_of_day = ts.rem_euclid(sec_per_day);
    let hour = sec_of_day / 3600;
    let min = (sec_of_day % 3600) / 60;
    let sec = sec_of_day % 60;
    day += 719468;
    let era = if day >= 0 { day } else { day - 146_096 } / 146_097;
    let doe = (day - era * 146_097) as u32;
    let yoe = (doe - doe / 1020 + doe / 1461 - doe / 146_096) / 365;
    let y = i64::from(yoe) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}+0000")
}

fn module_info(vm: &mut Vm) -> Vec<InfoItem> {
    let row = |a: &str, b: &str| InfoItem::Row(vec![a.to_string(), b.to_string()]);
    let startup_ok = ACCEL_STARTUP_OK.load(Ordering::Acquire);
    let file_cache_only = FILE_CACHE_ONLY.load(Ordering::Acquire);
    let accel_enabled = ZCG.with(|g| g.borrow().accelerator_enabled);
    let enabled = accel_enabled || file_cache_only;
    let opt_enabled = vm.ini_bool("opcache.enable")
        && startup_ok
        && vm.ini_long("opcache.optimization_level") != 0;
    let file_cache_set = !get_ini_string(vm, "opcache.file_cache").is_empty();
    let raw_buf = vm.ini_string("opcache.jit_buffer_size").unwrap_or_default();
    let (raw_size, _) = php_support::ini::parse_quantity(&raw_buf);
    let jit_setting = get_ini_string(vm, "opcache.jit");
    let jit_setting_trimmed = jit_setting.trim();

    let jit_status_str = if !enabled
        || raw_size <= 0
        || jit_setting_trimmed.eq_ignore_ascii_case("disable")
        || jit_setting_trimmed.is_empty()
    {
        "Disabled"
    } else if let Ok(cfg) = JitConfig::parse(jit_setting_trimmed) {
        if !cfg.enabled {
            "Disabled"
        } else if cfg.on {
            "On"
        } else {
            "Off"
        }
    } else {
        "On"
    };

    let mut items = vec![
        InfoItem::TableStart,
        InfoItem::Header(vec![
            "Opcode Caching".into(),
            if enabled {
                "Up and Running".into()
            } else {
                "Disabled".into()
            },
        ]),
        row(
            "Optimization",
            if opt_enabled { "Enabled" } else { "Disabled" },
        ),
        row(
            "SHM Cache",
            if file_cache_only {
                "Disabled"
            } else {
                "Enabled"
            },
        ),
        row(
            "File Cache",
            if file_cache_set {
                "Enabled"
            } else {
                "Disabled"
            },
        ),
        row("JIT", jit_status_str),
    ];

    if file_cache_only {
        items.push(row("Startup", if startup_ok { "OK" } else { "Failed" }));
    } else if vm.ini_bool("opcache.enable") && startup_ok {
        if let Some(shm) = SHM.get() {
            items.push(row("Startup", "OK"));
            items.push(row("Shared memory model", "mmap"));
            items.push(row("Cache hits", &shm.hits().to_string()));
            let misses = if shm.memory_exhausted() {
                shm.misses()
            } else {
                shm.misses().saturating_sub(shm.blacklist_misses())
            };
            items.push(row("Cache misses", &misses.to_string()));
            items.push(row("Used memory", &shm.used_memory().to_string()));
            items.push(row("Free memory", &shm.free_memory().to_string()));
            items.push(row("Wasted memory", &shm.wasted_memory().to_string()));
            if shm.interned_buffer_size() > 0 {
                items.push(row(
                    "Interned Strings Used memory",
                    &shm.interned_used_memory().to_string(),
                ));
                items.push(row(
                    "Interned Strings Free memory",
                    &shm.interned_free_memory().to_string(),
                ));
            }
            items.push(row("Cached scripts", &shm.num_direct_entries().to_string()));
            items.push(row("Cached keys", &shm.num_entries().to_string()));
            items.push(row("Max keys", &shm.max_num_entries().to_string()));
            items.push(row("OOM restarts", &shm.oom_restarts().to_string()));
            items.push(row("Hash keys restarts", &shm.hash_restarts().to_string()));
            items.push(row("Manual restarts", &shm.manual_restarts().to_string()));
            items.push(row("Start time", &format_iso8601_utc(shm.start_time())));
            let last_r = shm.last_restart_time();
            items.push(row(
                "Last restart time",
                if last_r != 0 {
                    format_iso8601_utc(last_r)
                } else {
                    "none".into()
                }
                .as_str(),
            ));
            let force_r = shm.force_restart_time();
            items.push(row(
                "Last force restart time",
                if force_r != 0 {
                    format_iso8601_utc(force_r)
                } else {
                    "none".into()
                }
                .as_str(),
            ));
        }
    }

    items.push(InfoItem::TableEnd);
    items.push(InfoItem::IniEntries);
    items
}

#[allow(dead_code)]
fn parse_jit_mode(s: &str) -> (i64, i64, i64) {
    match JitConfig::parse(s) {
        Ok(cfg) => {
            if cfg.enabled && cfg.on {
                (cfg.kind, cfg.opt_level, cfg.opt_flags)
            } else {
                (0, 0, 0)
            }
        }
        Err(_) => (5, 4, 6),
    }
}

/// Fills the preload statistics of `opcache_get_status()` from what the
/// startup preload made persistent.
fn sync_preload_stats() {
    if ZCG.with(|g| g.borrow().preload_stats.is_some()) {
        return;
    }
    let Some(info) = Vm::preload_info() else {
        return;
    };
    let name = |z: &ZStr| String::from_utf8_lossy(z.as_bytes()).into_owned();
    let preloaded_functions: Vec<String> = info.functions.iter().map(name).collect();
    let preloaded_classes: Vec<String> = info.classes.iter().map(name).collect();
    let preloaded_scripts: Vec<String> = info.scripts.iter().map(name).collect();

    // The bytes the preload image takes in the segment, when there is one
    // (`ZCSG(preload_script)->dynamic_members.memory_consumption`); else
    // an estimate from what was preloaded.
    let memory_consumption = if let Some(image) = SHM.get().and_then(Shm::preload) {
        image.len()
    } else {
        let base_preload_mem = 16384;
        let script_mem: usize = if let Some(shm) = SHM.get() {
            let root_hash = ZCG.with(|g| g.borrow().root_hash);
            preloaded_scripts
                .iter()
                .filter_map(|s| {
                    shm.find(s.as_bytes(), root_hash)
                        .map(php_opcache::shm::SharedScript::memory_consumption)
                })
                .sum()
        } else {
            0
        };
        let func_class_mem = (preloaded_functions.len() + preloaded_classes.len()) * 512;
        base_preload_mem + script_mem + func_class_mem
    };

    let stats = PreloadStats {
        memory_consumption,
        functions: preloaded_functions,
        classes: preloaded_classes,
        scripts: preloaded_scripts,
    };

    ZCG.with(|g| {
        g.borrow_mut().preload_stats = Some(stats);
    });
}

/// The directives every include reads (`ZCG(accel_directives)`), cached per
/// `IniRegistry::generation`.
struct Directives {
    generation: Cell<u64>,
    /// opcache's own generation (`IniRegistry::module_generation`) and
    /// [`Vm::include_path_wrapped`], all the values below depend on.
    own: (u64, bool),
    /// Whether [`opcache_quick_include`] may answer: the segment serves
    /// the includes, by the names they have, without a word.
    quick: bool,
    enable: bool,
    for_sapi: bool,
    revalidate_path: bool,
    file_cache_only: bool,
    file_cache: Rc<str>,
    file_cache_read_only: bool,
    blacklist_filename: String,
    validate_timestamps: bool,
    revalidate_freq: i64,
    file_update_protection: i64,
    max_file_size: i64,
    validate_root: bool,
    record_warnings: bool,
    max_wasted_fraction: f64,
    force_restart_timeout: i64,
}

impl Directives {
    fn read(vm: &Vm) -> Directives {
        Directives {
            generation: Cell::new(vm.ini.generation()),
            own: Directives::own(vm),
            quick: vm.ini_bool("opcache.enable")
                && enabled_for_sapi(vm)
                && !vm.ini_bool("opcache.revalidate_path")
                && !vm.ini_bool("opcache.file_cache_only")
                && !vm.ini_bool("opcache.record_warnings")
                && !vm.include_path_wrapped(),
            enable: vm.ini_bool("opcache.enable"),
            for_sapi: enabled_for_sapi(vm),
            revalidate_path: vm.ini_bool("opcache.revalidate_path"),
            file_cache_only: vm.ini_bool("opcache.file_cache_only"),
            file_cache: Rc::from(get_ini_string(vm, "opcache.file_cache")),
            file_cache_read_only: vm.ini_bool("opcache.file_cache_read_only"),
            blacklist_filename: get_ini_string(vm, "opcache.blacklist_filename"),
            validate_timestamps: vm.ini_bool("opcache.validate_timestamps"),
            revalidate_freq: vm.ini_long("opcache.revalidate_freq"),
            file_update_protection: vm.ini_long("opcache.file_update_protection"),
            max_file_size: vm.ini_long("opcache.max_file_size"),
            validate_root: vm.ini_bool("opcache.validate_root"),
            record_warnings: vm.ini_bool("opcache.record_warnings"),
            max_wasted_fraction: max_wasted_fraction(vm),
            force_restart_timeout: vm.ini_long("opcache.force_restart_timeout"),
        }
    }

    fn own(vm: &Vm) -> (u64, bool) {
        (
            vm.ini.module_generation("Zend OPcache"),
            vm.include_path_wrapped(),
        )
    }

    fn current(vm: &Vm) -> Rc<Directives> {
        let generation = vm.ini.generation();
        DIRECTIVES.with(|d| {
            let mut d = d.borrow_mut();
            match &*d {
                Some(dirs) if dirs.generation.get() == generation => dirs.clone(),
                // Another module's directive changed (most applications
                // call `ini_set()` in every request).
                Some(dirs) if dirs.own == Directives::own(vm) => {
                    dirs.generation.set(generation);
                    QUICK_DIRECTIVES.with(|q| {
                        q.set(QuickDirectives {
                            generation,
                            ..q.get()
                        });
                    });
                    dirs.clone()
                }
                _ => {
                    let dirs = Rc::new(Directives::read(vm));
                    QUICK_DIRECTIVES.with(|q| {
                        q.set(QuickDirectives {
                            generation,
                            quick: dirs.quick,
                            validate: dirs.validate_timestamps,
                            freq: dirs.revalidate_freq,
                        });
                    });
                    *d = Some(dirs.clone());
                    dirs
                }
            }
        })
    }
}

thread_local! {
    /// [`Directives::current`]'s.
    static DIRECTIVES: RefCell<Option<Rc<Directives>>> = const { RefCell::new(None) };
    /// What [`opcache_quick_include`] asks of them.
    static QUICK_DIRECTIVES: Cell<QuickDirectives> = const {
        Cell::new(QuickDirectives {
            generation: 0,
            quick: false,
            validate: true,
            freq: 0,
        })
    };
}

/// The [`Directives`] every include of a cached file asks for.
#[derive(Clone, Copy)]
struct QuickDirectives {
    generation: u64,
    quick: bool,
    /// `opcache.validate_timestamps`.
    validate: bool,
    /// `opcache.revalidate_freq`.
    freq: i64,
}

/// The usual include of a cached file ([`php_vm::include::QuickIncludeHookFn`]):
/// what `opcache_resolve_hook` and `opcache_precompiled_hook` answer for a
/// script this thread has the unit of, asked for by its own path or another
/// absolute name it was found by before (`vendor/composer/../a.php`), whose
/// timestamp is still good. Anything else is left to them, with nothing
/// changed.
fn opcache_quick_include(vm: &mut Vm, filename: &ZStr, once: bool) -> QuickInclude {
    let dirs = QUICK_DIRECTIVES.with(Cell::get);
    if !dirs.quick
        || dirs.generation != vm.ini.generation()
        // (`file` may have another wrapper, which then opens the file.)
        || FILE_CACHE_ONLY.load(Ordering::Acquire)
        || php_streams::wrapper::has_volatile()
    {
        return QuickInclude::No;
    }
    let Some(shm) = SHM.get().filter(|shm| !shm.restart_in_progress()) else {
        return QuickInclude::No;
    };
    // (Before the lookup: what changes meanwhile is seen the next time.)
    let changes = shm.changes();
    let kept = ZCG.with(|g| {
        let g = g.borrow();
        if !g.accelerator_enabled
            || !g.counted
            || g.pending_key.is_some()
            || g.quick_tag != Some((changes, g.root_hash))
        {
            return None;
        }
        let at = g.quick.find(filename)?;
        g.quick.prefetch_after(at);
        let slot = g.quick.slots.get(at)?;
        if slot.script.corrupted()
            || !quick_timestamp_good(vm, slot.script, &slot.path, once, dirs, g.request_time)
        {
            return None;
        }
        if !vm.note_included_hashed(&slot.path, slot.path_hash) && once {
            return Some(QuickInclude::Included);
        }
        shm.count_hit();
        slot.script.record_hit(g.request_time);
        if slot.ahead.get()[0].is_null() {
            if let Some(ahead) = slot.unit.read_next() {
                slot.ahead.set(ahead);
            }
        }
        Some(QuickInclude::Unit(slot.unit.clone()))
    });
    match kept {
        Some(answer) => answer,
        // (Another name is a wrapper's, or looked for in the include path.)
        None if filename.as_bytes().first() != Some(&b'/') => QuickInclude::No,
        None => quick_include_first(vm, shm, filename, once, dirs, changes),
    }
}

/// Whether the file of `script`, whose own path is `path`, is what was
/// cached, as far as an include has to know: an `_once` of a file included
/// before does not look at it. (A changed file is discarded by the hooks
/// asked next.)
#[inline]
fn quick_timestamp_good(
    vm: &Vm,
    script: &SharedScript,
    path: &ZStr,
    once: bool,
    dirs: QuickDirectives,
    request_time: i64,
) -> bool {
    if !dirs.validate
        // (As `validate_timestamp_and_record` sees first.)
        || (dirs.freq > 0 && script.revalidate() >= request_time)
        || (once && vm.is_included(path))
    {
        return true;
    }
    let path = std::path::Path::new(std::ffi::OsStr::from_bytes(script.path()));
    validate_timestamp_and_record(script, path, request_time, dirs.freq)
}

/// [`opcache_quick_include`] of a name it has not answered for since the
/// segment changed: found in the segment, and kept for the next time.
#[cold]
#[inline(never)]
fn quick_include_first(
    vm: &mut Vm,
    shm: &'static Shm,
    filename: &ZStr,
    once: bool,
    dirs: QuickDirectives,
    changes: u64,
) -> QuickInclude {
    let name = filename.as_bytes();
    let found = ZCG.with(|g| {
        let g = g.borrow();
        if !g.accelerator_enabled || !g.counted || g.pending_key.is_some() {
            return None;
        }
        let script = shm.find_hashed(name, filename.hash_value(), g.root_hash)?;
        let local = g.local_units.get(&script.id)?;
        let path = &local.unit.main.code.filename;
        if script.corrupted() || script.path() != path.as_bytes() {
            return None;
        }
        let unfiltered = local.unfiltered.get().unwrap_or_else(|| {
            let is = !vm.source_filter_may_rewrite(path);
            local.unfiltered.set(Some(is));
            is
        });
        if !unfiltered {
            return None;
        }
        quick_timestamp_good(vm, script, path, once, dirs, g.request_time)
            .then(|| (script, local.unit.clone(), g.request_time))
    });
    let Some((script, unit, request_time)) = found else {
        return QuickInclude::No;
    };
    let path = unit.main.code.filename.clone();
    let path_hash = path.hash_value();
    php_vm::include::beyond_request(|| {
        ZCG.with(|g| {
            let mut g = g.borrow_mut();
            let tag = (changes, g.root_hash);
            let slot = QuickSlot {
                name: if filename.is_permanent() {
                    filename.clone()
                } else {
                    ZStr::from(name)
                },
                script,
                unit: unit.clone(),
                path: path.clone(),
                path_hash,
                ahead: Cell::new([std::ptr::null(); 3]),
            };
            g.keep_quick(tag, slot);
        });
    });
    if !vm.note_included_hashed(&path, path_hash) && once {
        return QuickInclude::Included;
    }
    shm.count_hit();
    script.record_hit(request_time);
    QuickInclude::Unit(unit)
}

/// Whether `path` is a stream path (`scheme://`), and whether opcache can
/// cache it (`file://` or `phar://`).
fn stream_path_kind(path: &[u8]) -> Option<bool> {
    let scheme = php_streams::wrapper::scheme_len(path);
    if scheme > 1 && path[scheme..].starts_with(b"://") {
        let cacheable = path.starts_with(b"file://") || path.starts_with(b"phar://");
        Some(cacheable)
    } else {
        None
    }
}

/// `accel_make_persistent_key` (`ZendAccelerator.c:1354`): builds the cache
/// key for `filename` without calling `realpath()`.
fn accel_make_persistent_key<'f>(vm: &mut Vm, filename: &'f [u8]) -> Option<Cow<'f, [u8]>> {
    if filename.starts_with(b"/") {
        return Some(Cow::Borrowed(filename));
    }
    if let Some(cacheable) = stream_path_kind(filename) {
        return cacheable.then_some(Cow::Borrowed(filename));
    }
    if !vm.ini_bool("opcache.use_cwd") {
        return Some(Cow::Borrowed(filename));
    }
    let cwd = match php_support::vcwd::current_dir() {
        Ok(c) => c.into_os_string().into_encoded_bytes(),
        Err(e) => {
            vm_accel_log(
                vm,
                AccelLog::Info,
                &format!(
                    "getcwd() failed for '{}' ({}), please try to set opcache.use_cwd to 0 in ini file",
                    String::from_utf8_lossy(filename),
                    e.raw_os_error().unwrap_or(0)
                ),
            );
            return None;
        }
    };
    let include_path = vm.ini.get("include_path").unwrap_or(b"");
    let mut key = Vec::with_capacity(filename.len() + cwd.len() + include_path.len() + 64);
    key.extend_from_slice(filename);
    key.push(b':');
    key.extend_from_slice(&cwd);
    if !include_path.is_empty() {
        key.push(b':');
        key.extend_from_slice(include_path);
    }
    // The executing script's directory, empty for a name with no `/` (the
    // CLI's `-r` code and stdin): an include from the script on stdin of a
    // file with its name is not the script.
    if vm.is_executing() {
        let (parent, _) = vm.current_location();
        let pbytes = parent.as_bytes();
        let mut len = pbytes.len();
        while len > 0 {
            len -= 1;
            if pbytes[len] == b'/' {
                break;
            }
        }
        key.push(b':');
        key.extend_from_slice(&pbytes[..len]);
    }
    Some(Cow::Owned(key))
}

/// Whether `filename` is the CLI's `-r` code (`Command line code`), which C
/// compiles through `zend_eval_string`, not `persistent_compile_file`.
fn is_non_file_script(filename: &[u8]) -> bool {
    filename == b"Command line code" || filename.is_empty()
}

/// The name of the CLI's script on standard input. C compiles it as a
/// file, from a `ZEND_HANDLE_FP` with no opened path
/// (`zend_stream_init_fp(stdin)`), so opcache caches it under this name as
/// given.
const STDIN_SCRIPT: &[u8] = b"Standard input code";

/// The `fstat` of standard input, the CLI's script handle
/// (`zend_get_file_handle_timestamp`, `ZEND_HANDLE_FP`): its modification
/// time and size; for a pipe, the time it was last written and 0. A time
/// of 0 ("possibly socket") gives none.
fn stdin_stat() -> Option<(i64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::metadata("/dev/stdin").ok()?;
    (m.mtime() != 0).then(|| (m.mtime(), m.size()))
}

/// The key path of `filename`.
fn script_key_path(filename: &ZStr) -> std::path::PathBuf {
    use std::os::unix::ffi::OsStringExt;
    let bytes = filename.as_bytes();
    let path = std::path::Path::new(std::ffi::OsStr::from_bytes(bytes));
    if is_normalized_absolute(bytes) {
        return path.to_path_buf();
    }
    let resolved = php_support::vcwd::resolve(path);
    // `php_resolve_path()`, through the realpath cache; a file that is not
    // there keeps the name it has.
    let bytes = resolved.as_os_str().as_bytes();
    match php_streams::vcwd::tsrm_realpath(bytes) {
        Some(real) if !bytes.is_empty() => std::ffi::OsString::from_vec(real).into(),
        _ => resolved,
    }
}

/// Whether `path` is absolute and normalized: no empty, `.` or `..`
/// segment and no trailing slash (`/` itself is not a script).
fn is_normalized_absolute(path: &[u8]) -> bool {
    let Some(rest) = path.strip_prefix(b"/") else {
        return false;
    };
    !rest.is_empty()
        && rest
            .split(|&b| b == b'/')
            .all(|seg| !seg.is_empty() && seg != b"." && seg != b"..")
}

/// The cache key of a resolved path as UTF-8.
#[allow(dead_code)]
fn key_string(path: &std::path::Path) -> String {
    match std::str::from_utf8(path.as_os_str().as_bytes()) {
        Ok(s) => s.to_owned(),
        Err(_) => path.to_string_lossy().into_owned(),
    }
}

/// `validate_timestamp_and_record` (`ZendAccelerator.c:1327`): checks if
/// `script` is still up to date at `request_time`, updating its `revalidate`
/// timestamp on success.
fn validate_timestamp_and_record(
    script: &SharedScript,
    check_path: &std::path::Path,
    request_time: i64,
    revalidate_freq: i64,
) -> bool {
    let stored_ts = script.timestamp();
    if stored_ts == 0 {
        // A preloaded script, or one another process has discarded since it
        // was looked up.
        return !script.corrupted();
    }
    if revalidate_freq > 0 && script.revalidate() >= request_time {
        return true;
    }
    let ok = if script_timestamp(check_path) == Some(stored_ts) {
        true
    } else {
        let orig = std::path::Path::new(std::ffi::OsStr::from_bytes(script.path()));
        script_timestamp(orig) == Some(stored_ts)
    };
    if ok {
        script.set_revalidate(request_time + revalidate_freq);
    }
    ok
}

/// `persistent_zend_resolve_path` (`ZendAccelerator.c:2922`): resolves an
/// include name through SHM's key table before touching the filesystem,
/// returning the cached full path without counting a hit. On miss, stashes
/// the relative key for `opcache_precompiled_hook` / `opcache_compile_hook`.
fn opcache_resolve_hook(vm: &mut Vm, filename: &ZStr) -> Option<ZStr> {
    let (accel_enabled, root_hash) = ZCG.with(|g| {
        let mut g = g.borrow_mut();
        g.cache_script = 0;
        (g.accelerator_enabled, g.root_hash)
    });
    if !accel_enabled || FILE_CACHE_ONLY.load(Ordering::Acquire) {
        ZCG.with(|g| g.borrow_mut().pending_key = None);
        return None;
    }
    let shm = SHM.get()?;
    let dirs = Directives::current(vm);
    if dirs.revalidate_path {
        ZCG.with(|g| g.borrow_mut().pending_key = None);
        return None;
    }
    let Some(key) = accel_make_persistent_key(vm, filename.as_bytes()) else {
        ZCG.with(|g| g.borrow_mut().pending_key = None);
        return None;
    };
    if let Some(script) = find_by_key(shm, &key, filename, root_hash) {
        if !script.corrupted() {
            ZCG.with(|g| {
                let mut g = g.borrow_mut();
                g.pending_key = None;
                if g.counted {
                    g.cache_script = std::ptr::from_ref(script) as usize;
                }
            });
            return Some(shared_path(script, filename));
        }
    }
    ZCG.with(|g| g.borrow_mut().pending_key = Some((filename.clone(), key.into_owned())));
    None
}

/// `persistent_compile_file`'s key of the primary script: the name the SAPI
/// opened it by (`file_handle->filename`), when that is not its full path
/// (`php a.php`). Nothing executes yet, so the key has no parent directory.
fn primary_script_key(vm: &mut Vm, filename: &ZStr) -> Option<Vec<u8>> {
    if filename.as_bytes() != vm.script_path.as_bytes() || vm.is_executing() {
        return None;
    }
    let given = vm.primary_script_name.clone()?;
    accel_make_persistent_key(vm, given.as_bytes())
        .map(std::borrow::Cow::into_owned)
        .filter(|k| k.as_slice() != filename.as_bytes())
}

/// The path of `script`, found for the include name `filename`: that
/// string itself when it is the path, as an autoloader's class map has it.
fn shared_path(script: &SharedScript, filename: &ZStr) -> ZStr {
    if script.path() == filename.as_bytes() {
        filename.clone()
    } else {
        ZStr::from(script.path())
    }
}

/// `zend_accel_hash_find` of `key`, the persistent key made from
/// `filename`: an absolute path is its own key, and its string's cached
/// hash is the table's (a class map's literal paths are hashed once, as
/// `ZSTR_H`), so the path is not hashed again.
fn find_by_key<'s>(
    shm: &'s php_opcache::shm::Shm,
    key: &[u8],
    filename: &ZStr,
    root_hash: u64,
) -> Option<&'s php_opcache::shm::SharedScript> {
    if key == filename.as_bytes() {
        shm.find_hashed(key, filename.hash_value(), root_hash)
    } else {
        shm.find(key, root_hash)
    }
}

/// Tries to serve `filename` from SHM (by key or resolved path) or file cache.
/// Returns `Ok(Some(unit))` on hit, or `Ok(None)` on miss (or hydrate-hit).
fn lookup_shm_or_file_cache(
    vm: &mut Vm,
    dirs: &Directives,
    filename: &ZStr,
) -> VmResult<Option<Rc<CompiledUnit>>> {
    let (accel_enabled, request_time, root_hash) = ZCG.with(|g| {
        let mut g = g.borrow_mut();
        // What is left of an earlier lookup is another script's: an include
        // that ended without a compile (the file was gone, or the lookup by
        // its full path found the bytecode another process had stored
        // meanwhile). The next compile would be kept as that script.
        g.hydrate_hit = None;
        (g.accelerator_enabled, g.request_time, g.root_hash)
    });
    let file_cache_only = FILE_CACHE_ONLY.load(Ordering::Acquire) || dirs.file_cache_only;

    // 1. SHM lookup
    if accel_enabled && !file_cache_only {
        if let Some(shm) = SHM.get() {
            if !shm.restart_is_active(&mut |ev| log_shm_event(vm, ev)) {
                let mut found: Option<(&SharedScript, Option<Vec<u8>>)> = None;
                // `ZCG(cache_persistent_script)`: what the resolver hook
                // found for this include (it returned that script's path).
                let cached = ZCG.with(|g| std::mem::take(&mut g.borrow_mut().cache_script));
                if cached != 0 && !dirs.revalidate_path {
                    // SAFETY: the hook set it with this request's read lock
                    // held (`counted`), which is kept until the request ends
                    // and clears it; no restart resets the segment, and so
                    // no script record goes away, before that.
                    let script = unsafe { &*(cached as *const SharedScript) };
                    if script.path() == filename.as_bytes() && !script.corrupted() {
                        found = Some((script, None));
                    }
                }
                if found.is_none() && !dirs.revalidate_path {
                    if let Some(key) = accel_make_persistent_key(vm, filename.as_bytes()) {
                        if let Some(script) = find_by_key(shm, &key, filename, root_hash) {
                            if !script.corrupted() {
                                // An include by a relative name the resolve
                                // hook did not find, served by its full path:
                                // that name's key is linked to the entry too
                                // (`zend_accel_add_key` in
                                // `persistent_compile_file`).
                                let pending = ZCG.with(|g| {
                                    g.borrow_mut()
                                        .pending_key
                                        .take()
                                        .map(|(_, k)| k)
                                        .filter(|k| *k != key)
                                });
                                found = Some((script, pending));
                            }
                        }
                    }
                }
                if found.is_none() {
                    let realpath = script_key_path(filename);
                    let real_bytes = realpath.as_os_str().as_bytes();
                    if let Some(script) = shm.find(real_bytes, root_hash) {
                        if !script.corrupted() {
                            let pending = ZCG.with(|g| {
                                g.borrow_mut()
                                    .pending_key
                                    .take()
                                    .map(|(_, k)| k)
                                    .filter(|k| k.as_slice() != real_bytes)
                            });
                            found = Some((script, pending));
                        }
                    }
                }

                if let Some((script, extra_key)) = found {
                    if counted() {
                        if let Some(key) = extra_key {
                            shm.add_key(
                                &key,
                                script.path(),
                                root_hash,
                                dirs.max_wasted_fraction,
                                dirs.force_restart_timeout,
                                request_time,
                                &mut |ev| log_shm_event(vm, ev),
                            );
                        }
                        let valid = if dirs.validate_timestamps {
                            let check_path =
                                std::path::Path::new(std::ffi::OsStr::from_bytes(script.path()));
                            if validate_timestamp_and_record(
                                script,
                                check_path,
                                request_time,
                                dirs.revalidate_freq,
                            ) {
                                true
                            } else {
                                php_vm::include::note_script_discarded();
                                shm.discard(
                                    script,
                                    dirs.max_wasted_fraction,
                                    dirs.force_restart_timeout,
                                    request_time,
                                    &mut |ev| log_shm_event(vm, ev),
                                );
                                false
                            }
                        } else {
                            true
                        };

                        if valid {
                            let script_path = shared_path(script, filename);
                            let local = ZCG.with(|g| {
                                g.borrow()
                                    .local_units
                                    .get(&script.id)
                                    .map(|l| l.unit.clone())
                            });
                            if let Some(unit) = local {
                                unit.clear_runtime_caches();
                                vm.install_persistent_unit(&unit, &script_path);
                                shm.count_hit();
                                script.record_hit(request_time);
                                if dirs.record_warnings {
                                    vm.emit_compile_warnings(&unit, &script_path)?;
                                }
                                return Ok(Some(unit));
                            }
                            // Cached by another process or thread: its bytecode
                            // image in the segment is decoded instead of
                            // compiling the source again (O6).
                            if let Some(unit) = unit_from_shm_payload(vm, script) {
                                vm.install_persistent_unit(&unit, &script_path);
                                ZCG.with(|g| {
                                    g.borrow_mut().keep_unit(script.id, &unit);
                                });
                                shm.count_hit();
                                script.record_hit(request_time);
                                if dirs.record_warnings {
                                    vm.emit_compile_warnings(&unit, &script_path)?;
                                }
                                return Ok(Some(unit));
                            }
                            // No usable image (none stored, or another
                            // compile fingerprint): count the SHM hit now and
                            // compile locally into `local_units` without
                            // counting a miss.
                            shm.count_hit();
                            script.record_hit(request_time);
                            ZCG.with(|g| {
                                g.borrow_mut().hydrate_hit = Some((script_path, script.id));
                            });
                            return Ok(None);
                        }
                    }
                }
            }
        }
    }

    // 2. Second-level file cache lookup
    if dirs.file_cache.is_empty() {
        return Ok(None);
    }
    let Some(fingerprint) = vm.compile_fingerprint() else {
        return Ok(None);
    };
    let realpath = script_key_path(filename);
    let expected_mtime = if dirs.validate_timestamps {
        match script_timestamp(&realpath) {
            Some(m) => m,
            None => return Ok(None),
        }
    } else {
        0
    };
    let cache_dir = std::path::Path::new(&*dirs.file_cache);
    let consistency_checks = vm.ini_bool("opcache.file_cache_consistency_checks");
    match file_cache::read_file_cache(
        cache_dir,
        &realpath,
        expected_mtime,
        dirs.validate_timestamps,
        consistency_checks,
        dirs.file_cache_read_only,
    ) {
        Ok(Some(payload)) => {
            let real_z = ZStr::from(realpath.as_os_str().as_bytes());
            let arrays = php_runtime::kept_array_bytes();
            if let Some(unit) = load_cached_unit(vm, &payload, fingerprint, &real_z) {
                let mut kept = false;
                if dirs.record_warnings {
                    vm.emit_compile_warnings(&unit, &real_z)?;
                }
                if accel_enabled && !file_cache_only {
                    if let Some(shm) = SHM.get() {
                        if counted() && !shm.memory_exhausted() && !shm.restart_pending() {
                            let pending =
                                ZCG.with(|g| g.borrow_mut().pending_key.take().map(|(_, k)| k));
                            if let Ok(added) = shm.add_script(
                                realpath.as_os_str().as_bytes(),
                                pending.as_deref(),
                                payload.mtime(),
                                dirs.validate_timestamps,
                                payload.len(),
                                request_time,
                                root_hash,
                                dirs.max_wasted_fraction,
                                dirs.force_restart_timeout,
                                &mut |ev| log_shm_event(vm, ev),
                            ) {
                                let (s, stored) = match added {
                                    Added::Stored(s) => (s, true),
                                    Added::Existing(s) => (s, false),
                                };
                                s.touch(request_time);
                                if stored {
                                    // The file cache's payload has the layout
                                    // the segment's does.
                                    shm.set_payload(s, &payload);
                                }
                                ZCG.with(|g| {
                                    g.borrow_mut().keep_unit(s.id, &unit);
                                });
                                kept = true;
                            }
                        }
                    }
                }
                if !kept {
                    drops_a_unit(arrays);
                }
                return Ok(Some(unit));
            }
        }
        Err(corrupted_msg) => {
            accel_log_warning(vm, &format!("{corrupted_msg}\n"));
        }
        Ok(None) => {}
    }
    Ok(None)
}

/// The hook the VM asks before it reads an included file: a cached unit
/// serves the include without reading the file from disk.
fn opcache_precompiled_hook(vm: &mut Vm, filename: &ZStr) -> VmResult<Option<Rc<CompiledUnit>>> {
    sync_preload_stats();
    let dirs = Directives::current(vm);
    if !ACCEL_STARTUP_OK.load(Ordering::Acquire) || !dirs.enable || !dirs.for_sapi {
        return Ok(None);
    }
    // After the check, as php-src finalizes the system id only in an
    // enabled accelerator: hashing every builtin function's name cost
    // ~1.5M instructions a request where the cache is off (the CLI's
    // default).
    ensure_system_id(vm);
    let unit = lookup_shm_or_file_cache(vm, &dirs, filename)?;
    if unit.is_none() {
        let is_hydrating = ZCG.with(|g| g.borrow().hydrate_hit.is_some());
        if !is_hydrating && is_normalized_absolute(filename.as_bytes()) {
            let realpath = script_key_path(filename);
            let mtime = script_timestamp(&realpath);
            ZCG.with(|g| {
                g.borrow_mut().lookup_missed = Some((filename.clone(), mtime));
            });
        }
    }
    Ok(unit)
}

/// The compile hook overriding `compile_source` for files.
fn opcache_compile_hook(
    vm: &mut Vm,
    src: Rc<[u8]>,
    filename: &ZStr,
    skip_shebang: bool,
) -> VmResult<CompileOutcome> {
    // The key `opcache_resolve_hook` made is of the name an include asks
    // for. A script that no include loads (the main script, an
    // `auto_prepend_file`, `spl_autoload()`) finds one only when an include
    // before it ended without a compile, and is not to be found by it.
    if !php_vm::include::take_compiling_include() {
        ZCG.with(|g| g.borrow_mut().pending_key = None);
    }
    persistent_compile(vm, src, filename, skip_shebang)
}

/// `persistent_compile_file`.
fn persistent_compile(
    vm: &mut Vm,
    src: Rc<[u8]>,
    filename: &ZStr,
    skip_shebang: bool,
) -> VmResult<CompileOutcome> {
    sync_preload_stats();
    if is_non_file_script(filename.as_bytes()) {
        return vm.compile_source_default(src, filename, false, skip_shebang);
    }
    let stdin = filename.as_bytes() == STDIN_SCRIPT;

    // Check if this compile is hydrating a SHM hit from another process.
    let hydrate_id = ZCG.with(|g| {
        let mut g = g.borrow_mut();
        match &g.hydrate_hit {
            Some((path, id)) if path.as_bytes() == filename.as_bytes() => {
                let id = *id;
                g.hydrate_hit = None;
                Some(id)
            }
            _ => None,
        }
    });
    if let Some(id) = hydrate_id {
        let res = compile_to_keep(vm, &src, filename, skip_shebang)?;
        if let CompileOutcome::Ok(ref unit) = res {
            ZCG.with(|g| {
                g.borrow_mut().keep_unit(id, unit);
            });
        }
        return Ok(res);
    }

    let dirs = Directives::current(vm);
    if !ACCEL_STARTUP_OK.load(Ordering::Acquire) || !dirs.enable || !dirs.for_sapi {
        return vm.compile_source_unoptimized(src, filename, skip_shebang);
    }
    // Only in an enabled accelerator, as php-src (see
    // `opcache_precompiled_hook`; a hydrate hit above comes from that
    // hook, which made the system id first).
    ensure_system_id(vm);
    // The path of a script to be kept is uncounted: every request lists it
    // among its included files, twice, and drops it again.
    let filename = &php_vm::include::beyond_request(|| ZStr::intern_permanent(filename.as_bytes()));

    let (accel_enabled, request_time, root_hash) = ZCG.with(|g| {
        let g = g.borrow();
        (g.accelerator_enabled, g.request_time, g.root_hash)
    });
    let file_cache_only = FILE_CACHE_ONLY.load(Ordering::Acquire) || dirs.file_cache_only;

    // Uncacheable stream wrappers bypass opcache.
    if matches!(stream_path_kind(filename.as_bytes()), Some(false)) {
        return vm.compile_source_unoptimized(src, filename, skip_shebang);
    }

    let missed = ZCG.with(|g| {
        g.borrow_mut()
            .lookup_missed
            .take()
            .filter(|(m, _)| m.as_bytes() == filename.as_bytes())
    });
    let just_missed = missed.is_some();

    // C looks the script on stdin up by its key only (it has no opened
    // path, so no full path and no file cache entry to find), and nothing
    // runs before the primary script to cache that key.
    if !just_missed && !stdin {
        if let Some(unit) = lookup_shm_or_file_cache(vm, &dirs, filename)? {
            return Ok(CompileOutcome::Ok(unit));
        }
        // Did lookup_shm_or_file_cache find a cross-process SHM hit to
        // hydrate? (The lookup forgot any other: this is `filename`'s.)
        let hydrate_id = ZCG.with(|g| g.borrow_mut().hydrate_hit.take().map(|(_, id)| id));
        if let Some(id) = hydrate_id {
            let res = compile_to_keep(vm, &src, filename, skip_shebang)?;
            if let CompileOutcome::Ok(ref unit) = res {
                ZCG.with(|g| {
                    g.borrow_mut().keep_unit(id, unit);
                });
            }
            return Ok(res);
        }
    }

    let pending_key = ZCG
        .with(|g| g.borrow_mut().pending_key.take().map(|(_, k)| k))
        .or_else(|| {
            if stdin {
                accel_make_persistent_key(vm, STDIN_SCRIPT)
                    .map(std::borrow::Cow::into_owned)
                    .filter(|k| k != STDIN_SCRIPT)
            } else {
                primary_script_key(vm, filename)
            }
        });
    let realpath = if stdin {
        std::path::PathBuf::from(std::ffi::OsStr::from_bytes(STDIN_SCRIPT))
    } else {
        script_key_path(filename)
    };
    let real_bytes = realpath.as_os_str().as_bytes();

    // If SHM is disabled for this request (e.g. restart pending from another
    // request, or file_cache_only), only use file cache if configured.
    let use_shm = if accel_enabled && !file_cache_only {
        if let Some(shm) = SHM.get() {
            if shm.restart_is_active(&mut |ev| log_shm_event(vm, ev)) || !counted() {
                false
            } else {
                shm.count_miss();
                if shm.memory_exhausted() || shm.restart_pending() {
                    // Behave like without the Accelerator (except file cache).
                    return compile_for_file_cache_only(
                        vm,
                        &dirs,
                        src,
                        filename,
                        &realpath,
                        skip_shebang,
                        missed.and_then(|(_, m)| m),
                    );
                }
                true
            }
        } else {
            false
        }
    } else {
        false
    };

    if !use_shm && !file_cache_only {
        return compile_for_file_cache_only(
            vm,
            &dirs,
            src,
            filename,
            &realpath,
            skip_shebang,
            missed.and_then(|(_, m)| m),
        );
    }

    // Blacklist check (`opcache_compile_file` in ZendAccelerator.c:1913),
    // of the opened path, which stdin has not.
    if !stdin
        && !dirs.blacklist_filename.is_empty()
        && blacklist_from(vm, &dirs.blacklist_filename)
            .is_some_and(|l| l.is_blacklisted(real_bytes))
    {
        if use_shm {
            if let Some(shm) = SHM.get() {
                shm.count_blacklist_miss();
            }
        }
        return vm.compile_source_unoptimized(src, filename, skip_shebang);
    }

    // Timestamp, file_update_protection, and max_file_size checks
    // (`ZendAccelerator.c:1921-1953`).
    let mtime =
        if dirs.validate_timestamps || dirs.file_update_protection > 0 || dirs.max_file_size > 0 {
            let mtime = match missed.and_then(|(_, m)| m) {
                Some(m) => Some(m),
                None => script_timestamp(&realpath),
            };
            let Some(mtime) = mtime else {
                return vm.compile_source_unoptimized(src, filename, skip_shebang);
            };
            if dirs.file_update_protection > 0 && request_time - dirs.file_update_protection < mtime
            {
                return vm.compile_source_unoptimized(src, filename, skip_shebang);
            }
            let size = if stdin {
                stdin_stat().map_or(0, |(_, size)| usize::try_from(size).unwrap_or(usize::MAX))
            } else {
                src.len()
            };
            if dirs.max_file_size > 0
                && size > usize::try_from(dirs.max_file_size).unwrap_or(usize::MAX)
            {
                if use_shm {
                    if let Some(shm) = SHM.get() {
                        shm.count_blacklist_miss();
                    }
                }
                return vm.compile_source_unoptimized(src, filename, skip_shebang);
            }
            mtime
        } else {
            0
        };

    let arrays = php_runtime::kept_array_bytes();
    let res = compile_to_keep(vm, &src, filename, skip_shebang)?;
    if let CompileOutcome::Ok(ref unit) = res {
        let mut kept = false;
        if use_shm {
            if let Some(shm) = SHM.get() {
                if let Ok(added) = shm.add_script(
                    real_bytes,
                    pending_key.as_deref(),
                    mtime,
                    dirs.validate_timestamps,
                    src.len() + 1024,
                    request_time,
                    root_hash,
                    dirs.max_wasted_fraction,
                    dirs.force_restart_timeout,
                    &mut |ev| log_shm_event(vm, ev),
                ) {
                    let (s, stored) = match added {
                        Added::Stored(s) => (s, true),
                        Added::Existing(s) => (s, false),
                    };
                    s.touch(request_time);
                    if stored {
                        // `ZendAccelerator.c:2037`: a script just compiled
                        // is not checked again before `revalidate_freq`
                        // seconds after this request's start.
                        if dirs.validate_timestamps {
                            s.set_revalidate(request_time + dirs.revalidate_freq);
                        }
                        let compiled = store_shm_payload(vm, shm, s, unit);
                        // (Preloading keeps every function.)
                        if let Some(compiled) = compiled.filter(|_| !Vm::is_preloading()) {
                            ZCG.with(|g| g.borrow_mut().compiled.push(compiled));
                        }
                    }
                    ZCG.with(|g| {
                        g.borrow_mut().keep_unit(s.id, unit);
                    });
                    kept = true;
                }
            }
        }
        if !kept {
            drops_a_unit(arrays);
        }
        let writable = !dirs.file_cache.is_empty() && !dirs.file_cache_read_only;
        if let (true, Some(fingerprint)) = (writable, vm.compile_fingerprint()) {
            let cache_dir = std::path::Path::new(&*dirs.file_cache);
            if let Err(msg) = store_in_file_cache(cache_dir, &realpath, mtime, fingerprint, unit) {
                accel_log_warning(vm, &format!("{msg}\n"));
            }
        }
    }
    Ok(res)
}

/// Compiles `src` for the unit to be kept, with C's ops of the script, from
/// the same parse.
fn compile_to_keep(
    vm: &mut Vm,
    src: &Rc<[u8]>,
    filename: &ZStr,
    skip_shebang: bool,
) -> VmResult<CompileOutcome> {
    vm.keep_next_parse_for_cache();
    let res = php_vm::kept_heap::compiling_a_script(|| {
        vm.with_ignore_other_files(|vm| {
            vm.compile_source_default(src.clone(), filename, false, skip_shebang)
        })
    })?;
    if let CompileOutcome::Ok(ref unit) = res {
        vm.call_registered_optimizer_passes();
        php_vm::kept_heap::compiling_a_script(|| {
            vm.compile_zend_ops_for_cache(unit, src, filename);
        });
    }
    Ok(res)
}

/// Compiles `src` and stores only in the file cache (when SHM is bypassed or
/// `file_cache_only=1`).
fn compile_for_file_cache_only(
    vm: &mut Vm,
    dirs: &Directives,
    src: Rc<[u8]>,
    filename: &ZStr,
    realpath: &std::path::Path,
    skip_shebang: bool,
    cached_mtime: Option<i64>,
) -> VmResult<CompileOutcome> {
    let writable = !dirs.file_cache.is_empty() && !dirs.file_cache_read_only;
    if !writable {
        return vm.compile_source_default(src, filename, false, skip_shebang);
    }
    let request_time = ZCG.with(|g| g.borrow().request_time);
    let mtime = match cached_mtime.or_else(|| script_timestamp(realpath)) {
        Some(m) => m,
        None => return vm.compile_source_default(src, filename, false, skip_shebang),
    };
    if dirs.file_update_protection > 0 && request_time - dirs.file_update_protection < mtime {
        return vm.compile_source_unoptimized(src, filename, skip_shebang);
    }
    drops_a_unit(php_runtime::kept_array_bytes());
    let res = compile_to_keep(vm, &src, filename, skip_shebang)?;
    if let CompileOutcome::Ok(ref unit) = res {
        if let Some(fingerprint) = vm.compile_fingerprint() {
            let cache_dir = std::path::Path::new(&*dirs.file_cache);
            if let Err(msg) = store_in_file_cache(cache_dir, realpath, mtime, fingerprint, unit) {
                accel_log_warning(vm, &format!("{msg}\n"));
            }
        }
    }
    Ok(res)
}

/// `zend_file_cache_script_store`.
fn store_in_file_cache(
    cache_dir: &std::path::Path,
    realpath: &std::path::Path,
    mtime_sec: i64,
    fingerprint: u64,
    unit: &CompiledUnit,
) -> Result<(), String> {
    let Ok(image) = php_vm::bytecode_cache::encode(unit) else {
        return Ok(());
    };
    let mut payload = Vec::with_capacity(8 + image.len());
    payload.extend_from_slice(&fingerprint.to_le_bytes());
    payload.extend_from_slice(&image);
    file_cache::write_file_cache(cache_dir, realpath, mtime_sec, &payload)
        .map(|_| ())
        .map_err(|(msg, _)| msg)
}

/// `zend_get_file_handle_timestamp`. The script on stdin, kept under its
/// name, not a path, is timed by `fstat` of its handle.
fn script_timestamp(path: &std::path::Path) -> Option<i64> {
    use php_streams::wrapper::{locate, STREAM_LOCATE_WRAPPERS_ONLY, URL_STAT_QUIET};
    let bytes = path.as_os_str().as_bytes();
    if bytes == STDIN_SCRIPT {
        return stdin_stat().map(|(mtime, _)| mtime);
    }
    let scheme = php_streams::wrapper::scheme_len(bytes);
    let is_url = scheme > 1 && bytes[scheme..].starts_with(b"://");
    if is_url && !bytes.starts_with(b"file://") {
        let located = locate(bytes, STREAM_LOCATE_WRAPPERS_ONLY)?;
        return match located
            .wrapper
            .url_stat(&located.path, URL_STAT_QUIET, None)
        {
            None => Some(1),
            Some(Ok(stat)) => Some(stat.mtime),
            Some(Err(())) => None,
        };
    }
    let plain = bytes.strip_prefix(b"file://").unwrap_or(bytes);
    let secs = php_streams::stat::mtime_of(plain)?;
    (secs >= 0).then_some(secs)
}

/// Decodes a file cache entry and installs it.
fn load_cached_unit(
    vm: &mut Vm,
    payload: &[u8],
    fingerprint: u64,
    filename: &ZStr,
) -> Option<Rc<CompiledUnit>> {
    let (stored, image) = payload.split_first_chunk::<8>()?;
    if u64::from_le_bytes(*stored) != fingerprint {
        return None;
    }
    let unit =
        php_vm::kept_heap::of_a_script(|| php_vm::bytecode_cache::decode(image).ok().map(Rc::new))?;
    vm.install_persistent_unit(&unit, filename);
    Some(unit)
}

/// `ZCSG(preload_script)`, the load half: the declarations another process
/// or thread preloaded into the segment, decoded for this VM. `None` when
/// there is no image, or it was compiled under other settings
/// ([`Vm::compile_fingerprint`]): the caller then runs the preload script.
fn shared_preload_load(vm: &mut Vm) -> Option<php_vm::PersistentDeclarations> {
    let image = SHM.get()?.preload()?;
    let fingerprint = vm.compile_fingerprint()?;
    let (stored, image) = image.split_first_chunk::<8>()?;
    if u64::from_le_bytes(*stored) != fingerprint {
        return None;
    }
    php_vm::bytecode_cache::decode_declarations(image).ok()
}

/// `ZCSG(preload_script)`, the store half: serializes the preload's
/// declarations into the segment, for every process and thread that starts
/// later ([`shared_preload_load`]). Not stored (`false`) when the image
/// cannot be serialized (a value without a compile-time form), does not fit
/// the segment's payload region, or the segment already took scripts: each
/// process or thread then runs the preload script itself.
fn shared_preload_publish(
    fingerprint: Option<u64>,
    declarations: &php_vm::PersistentDeclarations,
) -> bool {
    let (Some(shm), Some(fingerprint)) = (SHM.get(), fingerprint) else {
        return false;
    };
    let Ok(image) = php_vm::bytecode_cache::encode_declarations(declarations) else {
        return false;
    };
    let mut payload = Vec::with_capacity(8 + image.len());
    payload.extend_from_slice(&fingerprint.to_le_bytes());
    payload.extend_from_slice(&image);
    shm.set_preload(&payload)
}

/// Stores `unit`'s bytecode image in the segment with `script`, for the
/// other processes and threads that find the script (`zend_persist_script`).
/// A unit that cannot be serialized, or an image that does not fit, leaves
/// the script without a payload: each process then compiles it. Where the
/// unit's op arrays are now. (Only the process that added the script stores
/// a payload with it.)
fn store_shm_payload(
    vm: &mut Vm,
    shm: &Shm,
    script: &SharedScript,
    unit: &CompiledUnit,
) -> Option<(Bodies, Place)> {
    if script.payload().is_some() {
        return None;
    }
    let fingerprint = vm.compile_fingerprint()?.to_le_bytes();
    let encoded = php_vm::bytecode_cache::encode_in_two(&fingerprint, unit).ok()?;
    let [head, body] = &encoded.image;
    if !shm.set_payload_parts(script, &[head, body]) {
        return None;
    }
    let stored = script.payload()?;
    debug_assert_eq!(stored, encoded.image.concat());
    Some((encoded.bodies, place_of(stored.get(fingerprint.len()..)?)?))
}

/// The image `image` of a script in the segment.
fn place_of(image: &[u8]) -> Option<Place> {
    Some(Place {
        image: std::ptr::NonNull::from(image),
        generation: SHM.get()?.last_restart_time(),
        is_current: segment_is_of,
        blocks: Some(Blocks {
            find: |key| SHM.get()?.find_block(key),
            share: |generation, key, len, write| {
                SHM.get()?.share_block(generation, key, len, write)
            },
            same: |at| {
                SHM.get().is_some_and(|shm| shm.contains(at))
                    || STARTUP_STRINGS
                        .get()
                        .is_some_and(|s| s.binary_search(&at).is_ok())
            },
            numbers: |count| SHM.get()?.numbers(count),
            functions: |count| SHM.get()?.function_numbers(count),
        }),
    })
}

/// Decodes the bytecode image stored with `script`, when there is one and it
/// was compiled under the current [`Vm::compile_fingerprint`]. The unit
/// shares nothing with the other processes' and has empty run-time caches.
fn unit_from_shm_payload(vm: &mut Vm, script: &SharedScript) -> Option<Rc<CompiledUnit>> {
    let payload = script.payload()?;
    let fingerprint = vm.compile_fingerprint()?;
    let (stored, image) = payload.split_first_chunk::<8>()?;
    if u64::from_le_bytes(*stored) != fingerprint {
        return None;
    }
    // What preloading declares outlives a restart, after which the segment's
    // place of these scripts may be another one's.
    if Vm::is_preloading() {
        return php_vm::bytecode_cache::decode(image).ok().map(Rc::new);
    }
    let place = place_of(image)?;
    php_vm::kept_heap::of_a_script(|| {
        // SAFETY: the payload was stored by `store_shm_payload` (made by
        // `encode_after`) or from a file cache entry `load_cached_unit` had
        // decoded. It lies in the segment, which stays mapped (`SHM` is never
        // dropped), and is written once, before `payload()` finds it: its place
        // is handed out again only after a restart, which marks itself as
        // running first and changes `last_restart_time` before it ends.
        unsafe { php_vm::bytecode_cache::decode_in_place(place) }
            .ok()
            .map(Rc::new)
    })
}

/// Whether the segment was not restarted since `last_restart_time` was
/// `generation`.
fn segment_is_of(generation: i64) -> bool {
    debug_assert!(counted(), "the segment is read without the reader lock");
    SHM.get()
        .is_some_and(|shm| !shm.restart_in_progress() && shm.last_restart_time() == generation)
}

/// An include of a file that cannot be opened: with
/// `opcache.validate_timestamps=0` a cached script runs even after its file
/// was deleted (until `opcache_invalidate()`).
fn opcache_cached_include(vm: &mut Vm, name: &[u8]) -> VmResult<Option<(ZStr, Rc<CompiledUnit>)>> {
    let (accel_enabled, request_time, root_hash) = ZCG.with(|g| {
        let g = g.borrow();
        (g.accelerator_enabled, g.request_time, g.root_hash)
    });
    if !accel_enabled
        || FILE_CACHE_ONLY.load(Ordering::Acquire)
        || vm.ini_bool("opcache.validate_timestamps")
    {
        return Ok(None);
    }
    let Some(shm) = SHM.get() else {
        return Ok(None);
    };
    let mut found: Option<&SharedScript> = None;
    if !vm.ini_bool("opcache.revalidate_path") {
        if let Some(key) = accel_make_persistent_key(vm, name) {
            found = shm.find(&key, root_hash).filter(|s| !s.corrupted());
        }
    }
    if found.is_none() {
        let path = std::path::Path::new(std::ffi::OsStr::from_bytes(name));
        let full = if path.is_absolute() {
            path.to_path_buf()
        } else {
            match php_support::vcwd::current_dir() {
                Ok(cwd) => cwd.join(path),
                Err(_) => return Ok(None),
            }
        };
        let key = match (full.parent(), full.file_name()) {
            (Some(dir), Some(base)) => {
                std::fs::canonicalize(dir).map_or(full.clone(), |d| d.join(base))
            }
            _ => full,
        };
        found = shm
            .find(key.as_os_str().as_bytes(), root_hash)
            .filter(|s| !s.corrupted());
    }
    let Some(script) = found else {
        return Ok(None);
    };
    if !counted() {
        return Ok(None);
    }
    let filename = ZStr::from(script.path());
    let local = ZCG.with(|g| {
        g.borrow()
            .local_units
            .get(&script.id)
            .map(|l| l.unit.clone())
    });
    let unit = if let Some(unit) = local {
        unit.clear_runtime_caches();
        unit
    } else {
        let Some(unit) = unit_from_shm_payload(vm, script) else {
            return Ok(None);
        };
        ZCG.with(|g| g.borrow_mut().keep_unit(script.id, &unit));
        unit
    };
    vm.install_persistent_unit(&unit, &filename);
    shm.count_hit();
    script.record_hit(request_time);
    if vm.ini_bool("opcache.record_warnings") {
        vm.emit_compile_warnings(&unit, &filename)?;
    }
    Ok(Some((filename, unit)))
}

fn opcache_reset(vm: &mut Vm, _a: &mut Args) -> VmResult<Value> {
    if !validate_api_restriction(vm)? {
        return Ok(Value::Bool(false));
    }
    if !ACCEL_STARTUP_OK.load(Ordering::Acquire)
        || !vm.ini_bool("opcache.enable")
        || FILE_CACHE_ONLY.load(Ordering::Acquire)
    {
        return Ok(Value::Bool(false));
    }
    let Some(shm) = SHM.get() else {
        return Ok(Value::Bool(false));
    };
    if !shm.accelerator_enabled() {
        return Ok(Value::Bool(false));
    }
    let force_timeout = vm.ini_long("opcache.force_restart_timeout");
    shm.schedule_restart(RestartReason::User, now_secs(), force_timeout, &mut |ev| {
        log_shm_event(vm, ev);
    });
    Ok(Value::Bool(true))
}

fn opcache_get_status(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    sync_preload_stats();
    let include_scripts = if a.has(0) { a.bool(0) } else { true };
    if !validate_api_restriction(vm)? {
        return Ok(Value::Bool(false));
    }
    if !ACCEL_STARTUP_OK.load(Ordering::Acquire) {
        return Ok(Value::Bool(false));
    }

    let accel_enabled = ZCG.with(|g| g.borrow().accelerator_enabled);
    let file_cache_only = FILE_CACHE_ONLY.load(Ordering::Acquire);
    let file_cache_dir = get_ini_string(vm, "opcache.file_cache");

    let mut status = ZArray::new();
    status
        .make_mut()
        .insert(ZStr::from("opcache_enabled"), Value::Bool(accel_enabled));
    if !file_cache_dir.is_empty() {
        status.make_mut().insert(
            ZStr::from("file_cache"),
            Value::Str(ZStr::from(file_cache_dir)),
        );
    }
    if file_cache_only {
        status
            .make_mut()
            .insert(ZStr::from("file_cache_only"), Value::Bool(true));
        return Ok(Value::Array(status));
    }

    let Some(shm) = SHM.get() else {
        return Ok(Value::Bool(false));
    };

    status.make_mut().insert(
        ZStr::from("cache_full"),
        Value::Bool(shm.memory_exhausted()),
    );
    status.make_mut().insert(
        ZStr::from("restart_pending"),
        Value::Bool(shm.restart_pending()),
    );
    status.make_mut().insert(
        ZStr::from("restart_in_progress"),
        Value::Bool(shm.restart_in_progress()),
    );

    let total_memory = shm.memory_consumption();
    let used_memory = shm.used_memory();
    let free_memory = shm.free_memory();
    let wasted_memory = shm.wasted_memory();
    #[allow(clippy::cast_precision_loss)]
    let wasted_pct = if total_memory > 0 {
        (wasted_memory as f64 / total_memory as f64) * 100.0
    } else {
        0.0
    };

    let mut mem = ZArray::new();
    mem.make_mut()
        .insert(ZStr::from("used_memory"), Value::Int(used_memory as i64));
    mem.make_mut()
        .insert(ZStr::from("free_memory"), Value::Int(free_memory as i64));
    mem.make_mut().insert(
        ZStr::from("wasted_memory"),
        Value::Int(wasted_memory as i64),
    );
    mem.make_mut().insert(
        ZStr::from("current_wasted_percentage"),
        Value::Float(wasted_pct),
    );
    status
        .make_mut()
        .insert(ZStr::from("memory_usage"), Value::Array(mem));

    let interned_buf_size = shm.interned_buffer_size();
    if interned_buf_size > 0 {
        let mut interned = ZArray::new();
        interned.make_mut().insert(
            ZStr::from("buffer_size"),
            Value::Int(interned_buf_size as i64),
        );
        interned.make_mut().insert(
            ZStr::from("used_memory"),
            Value::Int(shm.interned_used_memory() as i64),
        );
        interned.make_mut().insert(
            ZStr::from("free_memory"),
            Value::Int(shm.interned_free_memory() as i64),
        );
        interned.make_mut().insert(
            ZStr::from("number_of_strings"),
            Value::Int(i64::from(shm.interned_string_count())),
        );
        status
            .make_mut()
            .insert(ZStr::from("interned_strings_usage"), Value::Array(interned));
    }

    let preload_stats = ZCG.with(|g| g.borrow().preload_stats.clone());
    let extra_preload = u64::from(preload_stats.is_some());
    let hits = shm.hits();
    let raw_misses = shm.misses();
    let blacklist_misses = shm.blacklist_misses();
    let shown_misses = if shm.memory_exhausted() {
        raw_misses
    } else {
        raw_misses.saturating_sub(blacklist_misses)
    };
    let reqs = hits.saturating_add(raw_misses);
    #[allow(clippy::cast_precision_loss)]
    let blacklist_miss_ratio = if reqs > 0 {
        (blacklist_misses as f64 / reqs as f64) * 100.0
    } else {
        0.0
    };
    #[allow(clippy::cast_precision_loss)]
    let hit_rate = if reqs > 0 {
        (hits as f64 / reqs as f64) * 100.0
    } else {
        0.0
    };

    let mut stats = ZArray::new();
    stats.make_mut().insert(
        ZStr::from("num_cached_scripts"),
        Value::Int(i64::from(shm.num_direct_entries()) + extra_preload as i64),
    );
    stats.make_mut().insert(
        ZStr::from("num_cached_keys"),
        Value::Int(i64::from(shm.num_entries()) + extra_preload as i64),
    );
    stats.make_mut().insert(
        ZStr::from("max_cached_keys"),
        Value::Int(i64::from(shm.max_num_entries())),
    );
    stats
        .make_mut()
        .insert(ZStr::from("hits"), Value::Int(hits as i64));
    stats
        .make_mut()
        .insert(ZStr::from("start_time"), Value::Int(shm.start_time()));
    stats.make_mut().insert(
        ZStr::from("last_restart_time"),
        Value::Int(shm.last_restart_time()),
    );
    stats.make_mut().insert(
        ZStr::from("oom_restarts"),
        Value::Int(shm.oom_restarts() as i64),
    );
    stats.make_mut().insert(
        ZStr::from("hash_restarts"),
        Value::Int(shm.hash_restarts() as i64),
    );
    stats.make_mut().insert(
        ZStr::from("manual_restarts"),
        Value::Int(shm.manual_restarts() as i64),
    );
    stats
        .make_mut()
        .insert(ZStr::from("misses"), Value::Int(shown_misses as i64));
    stats.make_mut().insert(
        ZStr::from("blacklist_misses"),
        Value::Int(blacklist_misses as i64),
    );
    stats.make_mut().insert(
        ZStr::from("blacklist_miss_ratio"),
        Value::Float(blacklist_miss_ratio),
    );
    stats
        .make_mut()
        .insert(ZStr::from("opcache_hit_rate"), Value::Float(hit_rate));
    status
        .make_mut()
        .insert(ZStr::from("opcache_statistics"), Value::Array(stats));

    if let Some(ref pstats) = preload_stats {
        let mut preload_arr = ZArray::new();
        preload_arr.make_mut().insert(
            ZStr::from("memory_consumption"),
            Value::Int(pstats.memory_consumption as i64),
        );
        preload_arr.make_mut().insert(
            ZStr::from("functions"),
            Value::Array(ZArray::from_values(
                pstats
                    .functions
                    .iter()
                    .map(|f| Value::Str(ZStr::from(f.as_str()))),
            )),
        );
        preload_arr.make_mut().insert(
            ZStr::from("classes"),
            Value::Array(ZArray::from_values(
                pstats
                    .classes
                    .iter()
                    .map(|c| Value::Str(ZStr::from(c.as_str()))),
            )),
        );
        preload_arr.make_mut().insert(
            ZStr::from("scripts"),
            Value::Array(ZArray::from_values(
                pstats
                    .scripts
                    .iter()
                    .map(|s| Value::Str(ZStr::from(s.as_str()))),
            )),
        );
        status
            .make_mut()
            .insert(ZStr::from("preload_statistics"), Value::Array(preload_arr));
    }

    if include_scripts && accel_enabled {
        if counted() {
            let validate_timestamps = vm.ini_bool("opcache.validate_timestamps");
            let mut scripts_arr = ZArray::new();
            if let Some(ref pstats) = preload_stats {
                let mut p = ZArray::new();
                p.make_mut()
                    .insert(ZStr::from("full_path"), Value::Str(ZStr::from("$PRELOAD$")));
                p.make_mut().insert(ZStr::from("hits"), Value::Int(0));
                p.make_mut().insert(
                    ZStr::from("memory_consumption"),
                    Value::Int(pstats.memory_consumption as i64),
                );
                p.make_mut().insert(
                    ZStr::from("last_used"),
                    Value::Str(ZStr::from(format_ctime(0))),
                );
                p.make_mut()
                    .insert(ZStr::from("last_used_timestamp"), Value::Int(0));
                if validate_timestamps {
                    p.make_mut().insert(ZStr::from("timestamp"), Value::Int(0));
                }
                p.make_mut().insert(ZStr::from("revalidate"), Value::Int(0));
                scripts_arr
                    .make_mut()
                    .insert(ZStr::from("$PRELOAD$"), Value::Array(p));
            }
            // Keyed by the entry's key (`cache_entry->key`), which is not
            // the script's path when the path was an alias before.
            for (key, script) in shm.scripts() {
                let last_used = script.last_used();
                let mut s = ZArray::new();
                s.make_mut().insert(
                    ZStr::from("full_path"),
                    Value::Str(ZStr::from(script.path())),
                );
                s.make_mut()
                    .insert(ZStr::from("hits"), Value::Int(script.hits() as i64));
                s.make_mut().insert(
                    ZStr::from("memory_consumption"),
                    Value::Int(script.memory_consumption() as i64),
                );
                s.make_mut().insert(
                    ZStr::from("last_used"),
                    Value::Str(ZStr::from(format_ctime(last_used))),
                );
                s.make_mut()
                    .insert(ZStr::from("last_used_timestamp"), Value::Int(last_used));
                if validate_timestamps {
                    s.make_mut()
                        .insert(ZStr::from("timestamp"), Value::Int(script.timestamp()));
                }
                s.make_mut()
                    .insert(ZStr::from("revalidate"), Value::Int(script.revalidate()));
                scripts_arr
                    .make_mut()
                    .insert(ZStr::from(key), Value::Array(s));
            }
            status
                .make_mut()
                .insert(ZStr::from("scripts"), Value::Array(scripts_arr));
        }
    }

    let jit = build_jit_status(vm);
    status
        .make_mut()
        .insert(ZStr::from("jit"), Value::Array(jit));

    Ok(Value::Array(status))
}

fn build_jit_status(vm: &Vm) -> ZArray {
    let raw_buf = vm.ini_string("opcache.jit_buffer_size").unwrap_or_default();
    let (raw_size_signed, _) = php_support::ini::parse_quantity(&raw_buf);
    let raw_size = raw_size_signed.max(0) as usize;
    let jit_setting = get_ini_string(vm, "opcache.jit");
    let jit_setting_trimmed = jit_setting.trim();
    let parsed_jit = JitConfig::parse(jit_setting_trimmed);

    let ensure_buf = |raw_size: usize| -> (i64, i64) {
        ZCG.with(|g| {
            let mut g = g.borrow_mut();
            if g.jit_buffer.as_ref().map(|b| b.raw_size) != Some(raw_size) {
                g.jit_buffer = Some(JitBuffer::new(raw_size));
            }
            g.jit_buffer
                .as_ref()
                .map_or((0, 0), |b| (b.size() as i64, b.free() as i64))
        })
    };

    let mut jit = ZArray::new();
    match parsed_jit {
        Ok(cfg) if !cfg.enabled => {
            jit.make_mut()
                .insert(ZStr::from("enabled"), Value::Bool(false));
            jit.make_mut().insert(ZStr::from("on"), Value::Bool(false));
            jit.make_mut().insert(ZStr::from("kind"), Value::Int(0));
            jit.make_mut()
                .insert(ZStr::from("opt_level"), Value::Int(0));
            jit.make_mut()
                .insert(ZStr::from("opt_flags"), Value::Int(0));
            jit.make_mut()
                .insert(ZStr::from("buffer_size"), Value::Int(0));
            jit.make_mut()
                .insert(ZStr::from("buffer_free"), Value::Int(0));
        }
        Ok(cfg) if raw_size == 0 => {
            jit.make_mut()
                .insert(ZStr::from("enabled"), Value::Bool(false));
            jit.make_mut().insert(ZStr::from("on"), Value::Bool(false));
            jit.make_mut()
                .insert(ZStr::from("kind"), Value::Int(cfg.kind));
            jit.make_mut()
                .insert(ZStr::from("opt_level"), Value::Int(cfg.opt_level));
            jit.make_mut()
                .insert(ZStr::from("opt_flags"), Value::Int(cfg.opt_flags));
            jit.make_mut()
                .insert(ZStr::from("buffer_size"), Value::Int(0));
            jit.make_mut()
                .insert(ZStr::from("buffer_free"), Value::Int(0));
        }
        Ok(cfg) => {
            let (buf_size, buf_free) = ensure_buf(raw_size);
            jit.make_mut()
                .insert(ZStr::from("enabled"), Value::Bool(cfg.enabled));
            jit.make_mut().insert(ZStr::from("on"), Value::Bool(cfg.on));
            jit.make_mut()
                .insert(ZStr::from("kind"), Value::Int(cfg.kind));
            jit.make_mut()
                .insert(ZStr::from("opt_level"), Value::Int(cfg.opt_level));
            jit.make_mut()
                .insert(ZStr::from("opt_flags"), Value::Int(cfg.opt_flags));
            jit.make_mut()
                .insert(ZStr::from("buffer_size"), Value::Int(buf_size));
            jit.make_mut()
                .insert(ZStr::from("buffer_free"), Value::Int(buf_free));
        }
        Err(_) => {
            if raw_size == 0 {
                jit.make_mut()
                    .insert(ZStr::from("enabled"), Value::Bool(false));
                jit.make_mut().insert(ZStr::from("on"), Value::Bool(false));
                jit.make_mut().insert(ZStr::from("kind"), Value::Int(5));
                jit.make_mut()
                    .insert(ZStr::from("opt_level"), Value::Int(4));
                jit.make_mut()
                    .insert(ZStr::from("opt_flags"), Value::Int(6));
                jit.make_mut()
                    .insert(ZStr::from("buffer_size"), Value::Int(0));
                jit.make_mut()
                    .insert(ZStr::from("buffer_free"), Value::Int(0));
            } else {
                let (buf_size, buf_free) = ensure_buf(raw_size);
                jit.make_mut()
                    .insert(ZStr::from("enabled"), Value::Bool(true));
                jit.make_mut().insert(ZStr::from("on"), Value::Bool(true));
                jit.make_mut().insert(ZStr::from("kind"), Value::Int(5));
                jit.make_mut()
                    .insert(ZStr::from("opt_level"), Value::Int(4));
                jit.make_mut()
                    .insert(ZStr::from("opt_flags"), Value::Int(6));
                jit.make_mut()
                    .insert(ZStr::from("buffer_size"), Value::Int(buf_size));
                jit.make_mut()
                    .insert(ZStr::from("buffer_free"), Value::Int(buf_free));
            }
        }
    }
    jit
}

fn opcache_compile_file(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    sync_preload_stats();
    let filename_z = a.str(0);

    if !ACCEL_STARTUP_OK.load(Ordering::Acquire) {
        let (file, line) = vm.current_location();
        let file_s = file.to_string_lossy();
        vm.error(
            8,
            &format!(
                "Zend OPcache has not been properly started, can't compile file in {file_s} on line {line}"
            ),
        )?;
        return Ok(Value::Bool(false));
    }

    let path = php_support::vcwd::resolve(std::path::Path::new(std::ffi::OsStr::from_bytes(
        filename_z.as_bytes(),
    )));
    let realpath = match std::fs::canonicalize(&path) {
        Ok(p) => p,
        Err(_) => return Ok(Value::Bool(false)),
    };
    let real_z = ZStr::from(realpath.as_os_str().as_bytes());
    let dirs = Directives::current(vm);

    // (Not the key of an include that found nothing.)
    ZCG.with(|g| g.borrow_mut().pending_key = None);
    // Compute relative key if `filename` was relative and `revalidate_path=0`.
    if !dirs.revalidate_path && filename_z.as_bytes() != real_z.as_bytes() {
        if let Some(key) = accel_make_persistent_key(vm, filename_z.as_bytes()) {
            ZCG.with(|g| g.borrow_mut().pending_key = Some((filename_z.clone(), key.into_owned())));
        }
    }

    if let Some(_unit) = lookup_shm_or_file_cache(vm, &dirs, &real_z)? {
        return Ok(Value::Bool(true));
    }

    let src = if let Ok(s) = std::fs::read(&realpath) {
        s
    } else {
        ZCG.with(|g| {
            let mut g = g.borrow_mut();
            g.pending_key = None;
            g.hydrate_hit = None;
        });
        return Ok(Value::Bool(false));
    };

    // Pass through `persistent_compile` so misses, blacklist,
    // file_update_protection, max_file_size, SHM and file_cache match
    // `persistent_compile_file`.
    let mtime = script_timestamp(&realpath);
    ZCG.with(|g| {
        g.borrow_mut().lookup_missed = Some((real_z.clone(), mtime));
    });
    match persistent_compile(vm, Rc::from(src), &real_z, true)? {
        CompileOutcome::Ok(_) => Ok(Value::Bool(true)),
        CompileOutcome::ParseError(e) => Err(Throw::Exception(e)),
        CompileOutcome::Fatal => Ok(Value::Bool(false)),
    }
}

fn opcache_invalidate(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let filename_z = a.str(0);
    let force = if a.has(1) { a.bool(1) } else { false };
    if !validate_api_restriction(vm)? {
        return Ok(Value::Bool(false));
    }
    let (accel_enabled, request_time, root_hash) = ZCG.with(|g| {
        let g = g.borrow();
        (g.accelerator_enabled, g.request_time, g.root_hash)
    });
    if !accel_enabled || FILE_CACHE_ONLY.load(Ordering::Acquire) {
        return Ok(Value::Bool(false));
    }
    let Some(shm) = SHM.get() else {
        return Ok(Value::Bool(false));
    };
    if !counted() {
        return Ok(Value::Bool(false));
    }

    let path = php_support::vcwd::resolve(std::path::Path::new(std::ffi::OsStr::from_bytes(
        filename_z.as_bytes(),
    )));
    let (realpath, mut file_found) = match std::fs::canonicalize(&path) {
        Ok(p) => (p, true),
        Err(_) => (path, false),
    };

    let file_cache_dir = get_ini_string(vm, "opcache.file_cache");
    ensure_system_id(vm);
    if !file_cache_dir.is_empty() && !vm.ini_bool("opcache.file_cache_read_only") {
        let cache_dir = std::path::Path::new(&file_cache_dir);
        file_cache::invalidate_file_cache(cache_dir, &realpath);
    }

    let validate_timestamps = vm.ini_bool("opcache.validate_timestamps");
    let max_wasted = max_wasted_fraction(vm);
    let force_timeout = vm.ini_long("opcache.force_restart_timeout");

    if let Some(script) = shm.find(realpath.as_os_str().as_bytes(), root_hash) {
        if !script.corrupted() {
            let stale = if force || !validate_timestamps || script.timestamp() == 0 {
                true
            } else {
                script_timestamp(&realpath) != Some(script.timestamp())
            };
            if stale {
                shm.discard(script, max_wasted, force_timeout, request_time, &mut |ev| {
                    log_shm_event(vm, ev);
                });
            }
            file_found = true;
        }
    }

    Ok(Value::Bool(file_found))
}

fn opcache_jit_blacklist(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let _ = a.opt(0);
    Ok(Value::Null)
}

fn opcache_get_configuration(vm: &mut Vm, _a: &mut Args) -> VmResult<Value> {
    if !validate_api_restriction(vm)? {
        return Ok(Value::Bool(false));
    }
    let mut config = ZArray::new();

    let mut dirs = ZArray::new();
    dirs.make_mut().insert(
        ZStr::from("opcache.enable"),
        Value::Bool(vm.ini_bool("opcache.enable")),
    );
    dirs.make_mut().insert(
        ZStr::from("opcache.enable_cli"),
        Value::Bool(vm.ini_bool("opcache.enable_cli")),
    );
    dirs.make_mut().insert(
        ZStr::from("opcache.use_cwd"),
        Value::Bool(vm.ini_bool("opcache.use_cwd")),
    );
    dirs.make_mut().insert(
        ZStr::from("opcache.validate_timestamps"),
        Value::Bool(vm.ini_bool("opcache.validate_timestamps")),
    );
    dirs.make_mut().insert(
        ZStr::from("opcache.validate_permission"),
        Value::Bool(vm.ini_bool("opcache.validate_permission")),
    );
    dirs.make_mut().insert(
        ZStr::from("opcache.validate_root"),
        Value::Bool(vm.ini_bool("opcache.validate_root")),
    );
    dirs.make_mut().insert(
        ZStr::from("opcache.dups_fix"),
        Value::Bool(vm.ini_bool("opcache.dups_fix")),
    );
    dirs.make_mut().insert(
        ZStr::from("opcache.revalidate_path"),
        Value::Bool(vm.ini_bool("opcache.revalidate_path")),
    );
    dirs.make_mut().insert(
        ZStr::from("opcache.log_verbosity_level"),
        Value::Int(vm.ini_long("opcache.log_verbosity_level")),
    );
    dirs.make_mut().insert(
        ZStr::from("opcache.memory_consumption"),
        Value::Int(ini_atoi(vm, "opcache.memory_consumption").saturating_mul(1024 * 1024)),
    );
    dirs.make_mut().insert(
        ZStr::from("opcache.interned_strings_buffer"),
        Value::Int(vm.ini_long("opcache.interned_strings_buffer")),
    );
    dirs.make_mut().insert(
        ZStr::from("opcache.max_accelerated_files"),
        Value::Int(ini_atoi(vm, "opcache.max_accelerated_files")),
    );
    dirs.make_mut().insert(
        ZStr::from("opcache.max_wasted_percentage"),
        Value::Float(max_wasted_fraction(vm)),
    );
    dirs.make_mut().insert(
        ZStr::from("opcache.force_restart_timeout"),
        Value::Int(vm.ini_long("opcache.force_restart_timeout")),
    );
    dirs.make_mut().insert(
        ZStr::from("opcache.revalidate_freq"),
        Value::Int(vm.ini_long("opcache.revalidate_freq")),
    );
    dirs.make_mut().insert(
        ZStr::from("opcache.preferred_memory_model"),
        Value::Str(ZStr::from(get_ini_string(
            vm,
            "opcache.preferred_memory_model",
        ))),
    );
    dirs.make_mut().insert(
        ZStr::from("opcache.blacklist_filename"),
        Value::Str(ZStr::from(get_ini_string(vm, "opcache.blacklist_filename"))),
    );
    dirs.make_mut().insert(
        ZStr::from("opcache.max_file_size"),
        Value::Int(vm.ini_long("opcache.max_file_size")),
    );
    dirs.make_mut().insert(
        ZStr::from("opcache.error_log"),
        Value::Str(ZStr::from(get_ini_string(vm, "opcache.error_log"))),
    );
    dirs.make_mut().insert(
        ZStr::from("opcache.protect_memory"),
        Value::Bool(vm.ini_bool("opcache.protect_memory")),
    );
    dirs.make_mut().insert(
        ZStr::from("opcache.save_comments"),
        Value::Bool(vm.ini_bool("opcache.save_comments")),
    );
    dirs.make_mut().insert(
        ZStr::from("opcache.record_warnings"),
        Value::Bool(vm.ini_bool("opcache.record_warnings")),
    );
    dirs.make_mut().insert(
        ZStr::from("opcache.enable_file_override"),
        Value::Bool(vm.ini_bool("opcache.enable_file_override")),
    );
    dirs.make_mut().insert(
        ZStr::from("opcache.optimization_level"),
        Value::Int(vm.ini_long("opcache.optimization_level")),
    );
    dirs.make_mut().insert(
        ZStr::from("opcache.lockfile_path"),
        Value::Str(ZStr::from(get_ini_string(vm, "opcache.lockfile_path"))),
    );
    dirs.make_mut().insert(
        ZStr::from("opcache.file_cache"),
        Value::Str(ZStr::from(get_ini_string(vm, "opcache.file_cache"))),
    );
    dirs.make_mut().insert(
        ZStr::from("opcache.file_cache_read_only"),
        Value::Bool(vm.ini_bool("opcache.file_cache_read_only")),
    );
    dirs.make_mut().insert(
        ZStr::from("opcache.file_cache_only"),
        Value::Bool(vm.ini_bool("opcache.file_cache_only")),
    );
    dirs.make_mut().insert(
        ZStr::from("opcache.file_cache_consistency_checks"),
        Value::Bool(vm.ini_bool("opcache.file_cache_consistency_checks")),
    );
    dirs.make_mut().insert(
        ZStr::from("opcache.file_update_protection"),
        Value::Int(vm.ini_long("opcache.file_update_protection")),
    );
    dirs.make_mut().insert(
        ZStr::from("opcache.opt_debug_level"),
        Value::Int(vm.ini_long("opcache.opt_debug_level")),
    );
    dirs.make_mut().insert(
        ZStr::from("opcache.restrict_api"),
        Value::Str(ZStr::from(get_ini_string(vm, "opcache.restrict_api"))),
    );
    dirs.make_mut().insert(
        ZStr::from("opcache.huge_code_pages"),
        Value::Bool(vm.ini_bool("opcache.huge_code_pages")),
    );
    dirs.make_mut().insert(
        ZStr::from("opcache.preload"),
        Value::Str(ZStr::from(get_ini_string(vm, "opcache.preload"))),
    );
    dirs.make_mut().insert(
        ZStr::from("opcache.preload_user"),
        Value::Str(ZStr::from(get_ini_string(vm, "opcache.preload_user"))),
    );
    dirs.make_mut().insert(
        ZStr::from("opcache.jit"),
        Value::Str(ZStr::from(get_ini_string(vm, "opcache.jit"))),
    );
    let jit_buf_raw = vm.ini_string("opcache.jit_buffer_size").unwrap_or_default();
    let (jit_buf_bytes, _) = php_support::ini::parse_quantity(&jit_buf_raw);
    dirs.make_mut().insert(
        ZStr::from("opcache.jit_buffer_size"),
        Value::Int(jit_buf_bytes),
    );
    dirs.make_mut().insert(
        ZStr::from("opcache.jit_debug"),
        Value::Int(vm.ini_long("opcache.jit_debug")),
    );
    dirs.make_mut().insert(
        ZStr::from("opcache.jit_bisect_limit"),
        Value::Int(vm.ini_long("opcache.jit_bisect_limit")),
    );
    dirs.make_mut().insert(
        ZStr::from("opcache.jit_blacklist_root_trace"),
        Value::Int(vm.ini_long("opcache.jit_blacklist_root_trace")),
    );
    dirs.make_mut().insert(
        ZStr::from("opcache.jit_blacklist_side_trace"),
        Value::Int(vm.ini_long("opcache.jit_blacklist_side_trace")),
    );
    dirs.make_mut().insert(
        ZStr::from("opcache.jit_hot_func"),
        Value::Int(vm.ini_long("opcache.jit_hot_func")),
    );
    dirs.make_mut().insert(
        ZStr::from("opcache.jit_hot_loop"),
        Value::Int(vm.ini_long("opcache.jit_hot_loop")),
    );
    dirs.make_mut().insert(
        ZStr::from("opcache.jit_hot_return"),
        Value::Int(vm.ini_long("opcache.jit_hot_return")),
    );
    dirs.make_mut().insert(
        ZStr::from("opcache.jit_hot_side_exit"),
        Value::Int(vm.ini_long("opcache.jit_hot_side_exit")),
    );
    dirs.make_mut().insert(
        ZStr::from("opcache.jit_max_exit_counters"),
        Value::Int(vm.ini_long("opcache.jit_max_exit_counters")),
    );
    dirs.make_mut().insert(
        ZStr::from("opcache.jit_max_loop_unrolls"),
        Value::Int(vm.ini_long("opcache.jit_max_loop_unrolls")),
    );
    dirs.make_mut().insert(
        ZStr::from("opcache.jit_max_polymorphic_calls"),
        Value::Int(vm.ini_long("opcache.jit_max_polymorphic_calls")),
    );
    dirs.make_mut().insert(
        ZStr::from("opcache.jit_max_recursive_calls"),
        Value::Int(vm.ini_long("opcache.jit_max_recursive_calls")),
    );
    dirs.make_mut().insert(
        ZStr::from("opcache.jit_max_recursive_returns"),
        Value::Int(vm.ini_long("opcache.jit_max_recursive_returns")),
    );
    dirs.make_mut().insert(
        ZStr::from("opcache.jit_max_root_traces"),
        Value::Int(vm.ini_long("opcache.jit_max_root_traces")),
    );
    dirs.make_mut().insert(
        ZStr::from("opcache.jit_max_side_traces"),
        Value::Int(vm.ini_long("opcache.jit_max_side_traces")),
    );
    dirs.make_mut().insert(
        ZStr::from("opcache.jit_prof_threshold"),
        Value::Float(
            vm.ini_string("opcache.jit_prof_threshold")
                .and_then(|v| std::str::from_utf8(&v).ok()?.trim().parse::<f64>().ok())
                .unwrap_or(0.005),
        ),
    );
    dirs.make_mut().insert(
        ZStr::from("opcache.jit_max_trace_length"),
        Value::Int(vm.ini_long("opcache.jit_max_trace_length")),
    );
    config
        .make_mut()
        .insert(ZStr::from("directives"), Value::Array(dirs));

    let mut ver = ZArray::new();
    ver.make_mut().insert(
        ZStr::from("version"),
        Value::Str(ZStr::from(php_vm::PHP_VERSION)),
    );
    ver.make_mut().insert(
        ZStr::from("opcache_product_name"),
        Value::Str(ZStr::from("Zend OPcache")),
    );
    config
        .make_mut()
        .insert(ZStr::from("version"), Value::Array(ver));

    let mut entries = ZArray::new();
    if let Some(list) = blacklist(vm) {
        for entry in &list.entries {
            let _ = entries
                .make_mut()
                .push(Value::Str(ZStr::from(entry.as_str())));
        }
    }
    config
        .make_mut()
        .insert(ZStr::from("blacklist"), Value::Array(entries));

    Ok(Value::Array(config))
}

fn opcache_is_script_cached(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    sync_preload_stats();
    let filename_z = a.str(0);
    if !validate_api_restriction(vm)? {
        return Ok(Value::Bool(false));
    }
    let (accel_enabled, request_time, root_hash) = ZCG.with(|g| {
        let g = g.borrow();
        (g.accelerator_enabled, g.request_time, g.root_hash)
    });
    if !accel_enabled || FILE_CACHE_ONLY.load(Ordering::Acquire) {
        return Ok(Value::Bool(false));
    }
    let Some(shm) = SHM.get() else {
        return Ok(Value::Bool(false));
    };
    if !counted() {
        return Ok(Value::Bool(false));
    }

    let validate_timestamps = vm.ini_bool("opcache.validate_timestamps");
    let revalidate_freq = vm.ini_long("opcache.revalidate_freq");

    let mut script = None;
    if let Some(key) = accel_make_persistent_key(vm, filename_z.as_bytes()) {
        script = shm.find(&key, root_hash);
    }
    if script.is_none() {
        let path = php_support::vcwd::resolve(std::path::Path::new(std::ffi::OsStr::from_bytes(
            filename_z.as_bytes(),
        )));
        if let Ok(realpath) = std::fs::canonicalize(&path) {
            script = shm.find(realpath.as_os_str().as_bytes(), root_hash);
        }
    }
    let cached = match script {
        Some(s) if !s.corrupted() => {
            if validate_timestamps {
                let check_path = std::path::Path::new(std::ffi::OsStr::from_bytes(s.path()));
                validate_timestamp_and_record(s, check_path, request_time, revalidate_freq)
            } else {
                true
            }
        }
        _ => false,
    };
    Ok(Value::Bool(cached))
}

fn opcache_is_script_cached_in_file_cache(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let filename_z = a.str(0);
    if !validate_api_restriction(vm)? {
        return Ok(Value::Bool(false));
    }
    let accel_enabled = ZCG.with(|g| g.borrow().accelerator_enabled);
    let file_cache_only = FILE_CACHE_ONLY.load(Ordering::Acquire);
    let file_cache_dir = get_ini_string(vm, "opcache.file_cache");
    ensure_system_id(vm);
    if !(accel_enabled || file_cache_only) || file_cache_dir.is_empty() {
        return Ok(Value::Bool(false));
    }

    let path = php_support::vcwd::resolve(std::path::Path::new(std::ffi::OsStr::from_bytes(
        filename_z.as_bytes(),
    )));
    let realpath = match std::fs::canonicalize(&path) {
        Ok(p) => p,
        Err(_) => return Ok(Value::Bool(false)),
    };
    let validate_timestamps = vm.ini_bool("opcache.validate_timestamps");
    let mtime_sec = script_timestamp(&realpath);
    let cache_dir = std::path::Path::new(&file_cache_dir);
    let cached = file_cache::is_script_cached_in_file_cache(
        cache_dir,
        &realpath,
        mtime_sec,
        validate_timestamps,
    );
    Ok(Value::Bool(cached))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Which include paths are taken as they are, without a `realpath`:
    /// an absolute path with no empty, `.` or `..` segment.
    #[test]
    fn normalized_absolute_paths_need_no_resolving() {
        for p in [
            "/a.php",
            "/srv/www/inc/f1.php",
            "/a/.hidden/b.php",
            "/a/b..c/x",
        ] {
            assert!(is_normalized_absolute(p.as_bytes()), "{p}");
        }
        for p in [
            "",
            "/",
            "a.php",
            "./a.php",
            "/a//b.php",
            "/a/b/",
            "/a/./b.php",
            "/a/../b.php",
            "/a/.",
            "/a/..",
            "//a.php",
        ] {
            assert!(!is_normalized_absolute(p.as_bytes()), "{p}");
        }
        assert_eq!(
            script_key_path(&ZStr::from("/srv/www/x.php")),
            std::path::PathBuf::from("/srv/www/x.php")
        );
    }

    /// A script without a time is a preloaded one, always up to date, or a
    /// discarded one: another process may discard it (its file was
    /// rewritten) after this one looked it up and before it asks whether
    /// the file changed.
    #[test]
    fn a_script_discarded_after_its_lookup_is_not_up_to_date() {
        let config = php_opcache::shm::Config {
            memory_consumption: 32 * 1024 * 1024,
            interned_strings_buffer: 0,
            max_accelerated_files: 200,
            lockfile_path: "/tmp".into(),
        };
        let shm = Shm::startup(&config, 1).unwrap();
        let path = std::path::Path::new(file!());
        let store = |name: &[u8], time| match shm
            .add_script(name, None, time, true, 4096, 5, 0, 0.05, 180, &mut |_| {})
            .unwrap()
        {
            Added::Stored(script) => script,
            Added::Existing(_) => panic!("stored before"),
        };
        let preloaded = store(b"/preloaded.php", 0);
        assert!(validate_timestamp_and_record(preloaded, path, 6, 2));
        let looked_up = store(b"/rewritten.php", 7);
        assert!(!looked_up.corrupted());
        shm.discard(looked_up, 0.05, 180, 6, &mut |_| {});
        assert!(!validate_timestamp_and_record(looked_up, path, 6, 0));
        assert!(!validate_timestamp_and_record(looked_up, path, 6, 2));
    }

    #[test]
    fn cache_keys_are_the_path_text() {
        let p = std::path::Path::new("/srv/www/\u{e9}t\u{e9}.php");
        assert_eq!(key_string(p), "/srv/www/\u{e9}t\u{e9}.php");
        let raw = std::path::Path::new(std::ffi::OsStr::from_bytes(b"/a/\xff.php"));
        assert_eq!(key_string(raw), "/a/\u{fffd}.php");
    }

    #[test]
    fn test_parse_jit_mode() {
        assert_eq!(parse_jit_mode("function"), (0, 5, 6));
        assert_eq!(parse_jit_mode("tracing"), (5, 4, 6));
        assert_eq!(parse_jit_mode("on"), (5, 4, 6));
        assert_eq!(parse_jit_mode("off"), (0, 0, 0));
        assert_eq!(parse_jit_mode("disable"), (0, 0, 0));
        assert_eq!(parse_jit_mode("0000"), (0, 0, 0));
        assert_eq!(parse_jit_mode("1254"), (5, 4, 6));
        assert_eq!(parse_jit_mode("0254"), (5, 4, 2));
        assert_eq!(parse_jit_mode("1154"), (5, 4, 5));
        assert_eq!(parse_jit_mode("1054"), (5, 4, 4));
        assert_eq!(parse_jit_mode("1205"), (0, 5, 6));
        assert_eq!(parse_jit_mode("1201"), (0, 1, 6));
        assert_eq!(parse_jit_mode("1235"), (3, 5, 6));
        assert_eq!(parse_jit_mode("254"), (5, 4, 2));
        assert_eq!(parse_jit_mode("invalid_mode"), (5, 4, 6));
    }

    #[test]
    fn accel_log_levels_and_format() {
        let path = std::env::temp_dir().join(format!("phprust-accel-log-{}", std::process::id()));
        let log = path.to_string_lossy().into_owned();
        let _ = std::fs::remove_file(&path);
        accel_log(2, &log, AccelLog::Info, "not written");
        accel_log(4, &log, AccelLog::Info, "Cached script '/x.php'");
        accel_log(4, &log, AccelLog::Debug, "Restart Scheduled! Reason: user");
        accel_log(
            1,
            &log,
            AccelLog::Fatal,
            "Preloading failed to getpwnam(\"nobody-x\")",
        );
        let written = std::fs::read_to_string(&path).unwrap_or_default();
        let _ = std::fs::remove_file(&path);
        let lines: Vec<&str> = written.lines().collect();
        assert_eq!(lines.len(), 3);
        let pid = format!(" ({}): ", std::process::id());
        assert!(lines[0].contains(&pid) && lines[0].ends_with("Message Cached script '/x.php'"));
        assert!(lines[1].ends_with("Debug Restart Scheduled! Reason: user"));
        assert!(lines[2].ends_with("Fatal Error Preloading failed to getpwnam(\"nobody-x\")"));
        assert_eq!(lines[0].find(" (").map(|i| i == 24), Some(true));
    }

    /// What was read of opcache's directives holds while only other
    /// modules' are changed, in the request and at its end.
    #[test]
    fn directives_are_read_again_only_for_opcaches_own() {
        let mut vm = Vm::with_extensions(
            &php_vm::VmOptions::default(),
            Box::new(std::io::sink()),
            &[&Opcache as &dyn Extension],
        );
        let mut d: Vec<php_support::diag::Diagnostic> = Vec::new();
        let first = Directives::current(&vm);
        vm.ini.ini_set("precision", b"6", &mut d);
        assert!(Rc::ptr_eq(&first, &Directives::current(&vm)));
        vm.ini.deactivate(&mut d);
        assert!(Rc::ptr_eq(&first, &Directives::current(&vm)));
        vm.ini.ini_set("opcache.revalidate_freq", b"7", &mut d);
        let now = Directives::current(&vm);
        assert!(!Rc::ptr_eq(&first, &now));
        assert_eq!(now.revalidate_freq, 7);
    }
}
