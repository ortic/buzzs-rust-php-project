// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Glue between the VM and the `php-streams` library.
//!
//! The library reports warnings through a thread-local diagnostics queue and
//! calls back into PHP (user-space wrappers and filters, `php://output`)
//! through traits that have no access to the VM. This module provides:
//!
//! * [`run`]: executes a library call with the VM reachable from those
//!   callbacks ([`with_vm`]), then emits the queued diagnostics as
//!   `func(): message` warnings and re-raises an exception thrown by a
//!   callback;
//! * synchronisation of the INI settings the library consults;
//! * conversion between VM values and the library's [`SValue`].

use php_runtime::{KeyRef, Kind};
use std::cell::{Cell, RefCell};

use php_runtime::{ArrayKey, Value, ZArray, ZStr};
use php_streams::diag;
use php_streams::state;
use php_streams::value::{Key as SKey, Value as SValue};
use php_vm::ext::{Throw, VmResult};
use php_vm::Vm;

thread_local! {
    /// The VM lent to library callbacks for the duration of [`enter`].
    static VM_PTR: Cell<*mut Vm> = const { Cell::new(std::ptr::null_mut()) };
    /// The first exception (or exit) raised inside a callback, re-raised
    /// when control returns to the native function.
    static PENDING: RefCell<Option<Throw>> = const { RefCell::new(None) };
    /// Whether [`PENDING`] holds a throw: every stream call asks, almost
    /// always for none (a `Cell`, no borrow).
    static PENDING_SET: Cell<bool> = const { Cell::new(false) };
    /// While set, [`flush_diags`] leaves the diagnostics queued (a hook is
    /// running with its stream taken out of the resource).
    static DEFER_FLUSH: Cell<bool> = const { Cell::new(false) };
    /// The contexts of the running (nested) operations that have one, each
    /// with its operation's depth: most operations have none (the default
    /// context is no operation context), and push nothing.
    static OP_CONTEXTS: RefCell<Vec<(usize, php_streams::context::ContextRef)>> =
        const { RefCell::new(Vec::new()) };
    /// The number of running operations.
    static OP_DEPTH: Cell<usize> = const { Cell::new(0) };
    /// The INI generation and the library settings last derived from it
    /// by [`sync_settings`].
    /// The INI generation the settings were read at, the settings, and
    /// [`state::settings_writes`] right after they were last applied.
    static SYNCED: RefCell<Option<(u64, state::Settings, u64)>> = const { RefCell::new(None) };
}

/// What the operations under way on one stack keep here, in
/// [`crate::errors`], in [`crate::userwrap`] and in the library's queue.
struct Operations {
    depth: usize,
    contexts: Vec<(usize, php_streams::context::ContextRef)>,
    context: Option<php_streams::context::ContextRef>,
    pending: Option<Throw>,
    defer_flush: bool,
    last_object: Option<php_runtime::Obj>,
    diagnostics: Vec<diag::Diagnostic>,
}

thread_local! {
    /// The stack (the thread's own or a fiber's) whose operations the state
    /// above is about.
    static STACK: Cell<u64> = const { Cell::new(0) };
    /// The state of the other stacks with an operation under way: a user
    /// wrapper's method, a filter or an error handler suspended the fiber.
    static OTHERS: RefCell<Vec<(u64, Operations)>> = const { RefCell::new(Vec::new()) };
}

/// Makes the state the running stack's own. Called where an operation
/// begins, and where one goes on after PHP code.
#[inline]
pub(crate) fn on_own_stack() {
    let now = php_runtime::fiber_local::current();
    if STACK.with(Cell::get) != now {
        change_stack(now);
    }
}

#[cold]
fn change_stack(now: u64) {
    let before = STACK.with(|s| s.replace(now));
    let ops = Operations {
        depth: OP_DEPTH.with(|d| d.replace(0)),
        contexts: OP_CONTEXTS.with(|c| std::mem::take(&mut *c.borrow_mut())),
        context: crate::errors::swap_operation_context(None),
        pending: take_pending_here(),
        defer_flush: DEFER_FLUSH.with(|d| d.replace(false)),
        last_object: crate::userwrap::swap_last_object(None),
        diagnostics: diag::take(),
    };
    let idle = ops.depth == 0
        && ops.contexts.is_empty()
        && ops.context.is_none()
        && ops.pending.is_none()
        && !ops.defer_flush
        && ops.last_object.is_none()
        && ops.diagnostics.is_empty();
    let own = OTHERS.with(|o| {
        let mut o = o.borrow_mut();
        let own = o
            .iter()
            .position(|(stack, _)| *stack == now)
            .map(|i| o.swap_remove(i).1);
        if !idle {
            o.push((before, ops));
        }
        own
    });
    let Some(own) = own else {
        return;
    };
    OP_DEPTH.with(|d| d.set(own.depth));
    OP_CONTEXTS.with(|c| *c.borrow_mut() = own.contexts);
    crate::errors::swap_operation_context(own.context);
    if let Some(t) = own.pending {
        set_pending_here(t);
    }
    DEFER_FLUSH.with(|d| d.set(own.defer_flush));
    crate::userwrap::swap_last_object(own.last_object);
    for d in own.diagnostics.into_iter().rev() {
        diag::push_front(d);
    }
}

/// The request ends: nothing is left of operations no fiber will go on
/// with.
pub(crate) fn shutdown() {
    drop(OTHERS.with(|o| std::mem::take(&mut *o.borrow_mut())));
}

/// Restores the previous VM pointer when a scope ends (also on unwind).
struct Restore(*mut Vm);

impl Drop for Restore {
    fn drop(&mut self) {
        VM_PTR.with(|p| p.set(self.0));
    }
}

/// Runs `f` with `vm` reachable through [`with_vm`].
///
/// The `&mut Vm` borrow is held for the whole call, so the VM is only ever
/// accessed through the pointer while the caller cannot touch it.
pub fn enter<R>(vm: &mut Vm, f: impl FnOnce() -> R) -> R {
    sync_settings(vm);
    enter_nosync(vm, f)
}

/// [`enter`] without re-reading the INI settings (operations on an open
/// stream do not consult them).
fn enter_nosync<R>(vm: &mut Vm, f: impl FnOnce() -> R) -> R {
    let ptr: *mut Vm = vm;
    let prev = VM_PTR.with(|p| p.replace(ptr));
    let _restore = Restore(prev);
    f()
}

/// Calls `f` with the VM lent by the innermost [`enter`], or returns `None`
/// when no native function is running (e.g. a resource destroyed by the
/// VM's garbage handling).
pub fn with_vm<R>(f: impl FnOnce(&mut Vm) -> R) -> Option<R> {
    let ptr = VM_PTR.with(|p| p.replace(std::ptr::null_mut()));
    if ptr.is_null() {
        return None;
    }
    let _restore = Restore(ptr);
    // SAFETY: `ptr` was derived from the `&mut Vm` passed to `enter`, whose
    // frame is still active (the pointer is reset when it returns). That
    // borrow is not used while `enter`'s closure runs, and the slot is
    // nulled for the duration of `f`, so this is the only live mutable
    // access path to the VM; nested `enter` calls reborrow from it.
    let vm = unsafe { &mut *ptr };
    let r = f(vm);
    on_own_stack();
    Some(r)
}

/// Whether a VM is currently reachable.
pub fn has_vm() -> bool {
    VM_PTR.with(|p| !p.get().is_null())
}

/// Records a throw raised inside a callback (the first one wins).
pub fn set_pending(t: Throw) {
    on_own_stack();
    set_pending_here(t);
}

fn set_pending_here(t: Throw) {
    PENDING.with(|p| {
        let mut p = p.borrow_mut();
        if p.is_none() {
            *p = Some(t);
            PENDING_SET.with(|s| s.set(true));
        }
    });
}

/// Whether a callback threw.
pub fn has_pending() -> bool {
    PENDING_SET.with(Cell::get)
}

/// Whether a callback raised a fatal error (`zend_bailout()`): unlike an
/// exception, a bailout skips the cleanup of the native frames it crosses.
pub fn pending_is_fatal() -> bool {
    has_pending() && PENDING.with(|p| matches!(*p.borrow(), Some(Throw::Fatal)))
}

/// Takes the pending throw.
pub fn take_pending() -> Option<Throw> {
    on_own_stack();
    take_pending_here()
}

fn take_pending_here() -> Option<Throw> {
    if !has_pending() {
        return None;
    }
    PENDING_SET.with(|s| s.set(false));
    PENDING.with(|p| p.borrow_mut().take())
}

/// Emits the queued library diagnostics through the VM.
pub fn flush_diags(vm: &mut Vm) {
    if DEFER_FLUSH.with(Cell::get) {
        return;
    }
    let diags = diag::take();
    if !diags.is_empty() {
        crate::errors::report(vm, diags);
        on_own_stack();
    }
}

/// Runs a library call (see [`enter`]), emits its diagnostics and
/// propagates an exception raised by a user callback.
pub fn run<R>(vm: &mut Vm, f: impl FnOnce() -> R) -> VmResult<R> {
    run_ex(vm, true, f)
}

/// [`run`] for operations on open streams (no INI synchronisation).
pub fn run_stream<R>(vm: &mut Vm, f: impl FnOnce() -> R) -> VmResult<R> {
    run_ex(vm, false, f)
}

/// `PHP_STREAM_ERROR_MAX_DEPTH`.
const MAX_OPERATION_DEPTH: usize = 1000;

fn run_ex<R>(vm: &mut Vm, sync: bool, f: impl FnOnce() -> R) -> VmResult<R> {
    on_own_stack();
    let depth = OP_DEPTH.with(Cell::get);
    if depth >= MAX_OPERATION_DEPTH {
        // php_stream_error_operation_begin() refuses the operation: its
        // errors stay with the enclosing one.
        vm.php_warning(&format!(
            "Stream error operation depth exceeded ({depth}), possible infinite recursion"
        ))?;
        let outer = take_pending();
        let r = if sync {
            enter(vm, f)
        } else {
            enter_nosync(vm, f)
        };
        let inner = take_pending();
        if let Some(t) = outer {
            set_pending(t);
        }
        return match inner {
            Some(t) => Err(t),
            None => Ok(r),
        };
    }
    // Diagnostics queued by library calls made outside a bridge scope
    // belong to their caller, which collects them with `take_diagnostics`.
    // A nested call (from PHP code a callback runs) is its own error
    // operation: the enclosing operation's errors stay queued until it
    // ends (`php_stream_error_operation_begin/end`).
    // (Inside a callback the VM is lent out, so `has_vm()` is false: the
    // operation depth tells nested calls apart from stray library calls.)
    // (Most operations start with nothing queued: no queue taken.)
    // A hook that defers its diagnostics ([`deferring_flush`]) is an
    // enclosing operation too: what it queued stays its own, and an
    // operation PHP code runs from it (a `cafile` object's `__toString()`
    // calling `fopen()`) reports its errors when it ends, under its own
    // function and line, as `php_stream_error_operation_end()` does.
    let deferred = DEFER_FLUSH.with(Cell::get);
    let enclosing = if diag::is_empty() {
        Vec::new()
    } else if has_vm() || depth > 0 || deferred {
        diag::take()
    } else {
        let _ = diag::take();
        Vec::new()
    };
    let outer = take_pending();
    let own = crate::errors::operation_context();
    let pushed = own.is_some();
    if let Some(ctx) = own {
        OP_CONTEXTS.with(|s| s.borrow_mut().push((depth, ctx)));
    }
    OP_DEPTH.with(|d| d.set(depth + 1));
    if deferred {
        DEFER_FLUSH.with(|d| d.set(false));
    }
    let r = if sync {
        enter(vm, f)
    } else {
        enter_nosync(vm, f)
    };
    if !diag::is_empty() {
        flush_diags(vm);
    }
    if deferred {
        DEFER_FLUSH.with(|d| d.set(true));
    }
    if !enclosing.is_empty() {
        for d in enclosing.into_iter().rev() {
            diag::push_front(d);
        }
    }
    if pushed {
        let ctx = OP_CONTEXTS.with(|s| s.borrow_mut().pop());
        drop(ctx);
    }
    OP_DEPTH.with(|d| d.set(depth));
    if depth == 0 {
        // The outermost operation ended: the object of a user stream it
        // opened and closed again (`file_get_contents()`) is released now.
        crate::userwrap::clear_last_object();
    } else {
        // The enclosing operation reports with its own context again.
        let ctx = OP_CONTEXTS.with(|s| {
            s.borrow()
                .last()
                .filter(|(d, _)| *d == depth - 1)
                .map(|(_, c)| std::rc::Rc::clone(c))
        });
        crate::errors::set_operation_context(ctx);
    }
    let inner = take_pending();
    if let Some(t) = outer {
        set_pending(t);
    }
    match inner {
        Some(t) => Err(t),
        None => Ok(r),
    }
}

/// Whether no stream operation is running: none on the operation stack,
/// no VM lent to a callback, and no hook deferring its diagnostics
/// ([`deferring_flush`]), whose queue a self-contained operation would
/// take as nobody's.
pub(crate) fn outermost() -> bool {
    on_own_stack();
    !has_vm() && OP_DEPTH.with(Cell::get) == 0 && !DEFER_FLUSH.with(Cell::get)
}

/// [`run_stream`] of an outermost operation ([`outermost`]) that runs no
/// PHP code and needs no VM: an operation on an open plain-file, memory or
/// temp stream with no filter and no context. It needs no operation stack
/// entry and no VM lent; its diagnostics are reported once it has ended,
/// as `php_stream_error_operation_end()` reports them after it lowers the
/// operation depth.
pub(crate) fn run_self_contained<R>(vm: &mut Vm, f: impl FnOnce() -> R) -> VmResult<R> {
    // Diagnostics queued outside an operation belong to no one (`run_ex`).
    if !diag::is_empty() {
        let _ = diag::take();
    }
    let outer = take_pending();
    let r = f();
    if !diag::is_empty() {
        flush_diags(vm);
    }
    // The outermost operation ended (`run_ex`).
    crate::userwrap::clear_last_object();
    let inner = take_pending();
    if let Some(t) = outer {
        set_pending(t);
    }
    match inner {
        Some(t) => Err(t),
        None => Ok(r),
    }
}

/// For other extensions calling the library directly (outside [`run`]):
/// the queued diagnostic texts (without the `func(): ` prefix).
pub fn take_diagnostics() -> Vec<String> {
    diag::take()
        .iter()
        .map(php_streams::diag::Diagnostic::text)
        .collect()
}

/// Defers [`flush_diags`] while `f` runs.
pub fn deferring_flush<R>(f: impl FnOnce() -> R) -> R {
    let old = DEFER_FLUSH.with(|d| d.replace(true));
    let r = f();
    DEFER_FLUSH.with(|d| d.set(old));
    r
}

/// Copies the INI settings consulted by the streams layer.
pub fn sync_settings(vm: &Vm) {
    // Re-reading 13 directives costs thousands of instructions per stream
    // call; the registry generation tells whether any value can have
    // changed. The cached settings are still written back on every call,
    // because other code (open_basedir checks in session/PDO, SAPIs) may
    // have overwritten the library's copy in between; unless nothing
    // wrote it since (the library counts the writes).
    let generation = vm.ini.generation();
    let hit = SYNCED.with(|c| match &mut *c.borrow_mut() {
        Some((g, snap, writes)) if *g == generation => {
            if *writes != state::settings_writes() {
                state::update_settings(|s| apply_settings(s, snap));
                *writes = state::settings_writes();
            }
            true
        }
        _ => false,
    });
    if hit {
        return;
    }
    php_memlimit::with_script(|| read_settings(vm, generation));
}

/// The rest of [`sync_settings`]: both copies last until a value changes.
fn read_settings(vm: &Vm, generation: u64) {
    let get = |n: &str| vm.ini_string(n).unwrap_or_default();
    let snap = state::Settings {
        include_path: get("include_path"),
        open_basedir: crate::ini::effective_open_basedir(get("open_basedir")),
        sys_temp_dir: get("sys_temp_dir"),
        upload_tmp_dir: get("upload_tmp_dir"),
        allow_url_fopen: vm.ini_bool("allow_url_fopen"),
        allow_url_include: vm.ini_bool("allow_url_include"),
        auto_detect_line_endings: vm.ini_bool("auto_detect_line_endings"),
        default_socket_timeout: vm.ini_long("default_socket_timeout"),
        html_errors: vm.ini_bool("html_errors"),
        sapi_is_cli: crate::sapi_is_cli(),
        user_agent: vm.ini_string("user_agent").filter(|v| !v.is_empty()),
        from_address: vm.ini_string("from").filter(|v| !v.is_empty()),
        realpath_cache_size_limit: vm.ini_long("realpath_cache_size"),
        realpath_cache_ttl: vm.ini_long("realpath_cache_ttl"),
    };
    state::update_settings(|s| apply_settings(s, &snap));
    let writes = state::settings_writes();
    SYNCED.with(|c| *c.borrow_mut() = Some((generation, snap, writes)));
}

/// Copies every INI-derived field of `snap` into the library settings
/// (`clone_from` reuses the existing buffers).
fn apply_settings(s: &mut state::Settings, snap: &state::Settings) {
    s.include_path.clone_from(&snap.include_path);
    s.open_basedir.clone_from(&snap.open_basedir);
    s.sys_temp_dir.clone_from(&snap.sys_temp_dir);
    s.upload_tmp_dir.clone_from(&snap.upload_tmp_dir);
    s.allow_url_fopen = snap.allow_url_fopen;
    s.allow_url_include = snap.allow_url_include;
    s.auto_detect_line_endings = snap.auto_detect_line_endings;
    s.default_socket_timeout = snap.default_socket_timeout;
    s.html_errors = snap.html_errors;
    s.sapi_is_cli = snap.sapi_is_cli;
    s.user_agent.clone_from(&snap.user_agent);
    s.from_address.clone_from(&snap.from_address);
    s.realpath_cache_size_limit = snap.realpath_cache_size_limit;
    s.realpath_cache_ttl = snap.realpath_cache_ttl;
}

/// Forces the next [`sync_settings`] to re-read the INI values (state they
/// derive from changed outside the INI registry, e.g. the expanded
/// `open_basedir`).
pub(crate) fn invalidate_settings() {
    SYNCED.with(|c| *c.borrow_mut() = None);
}

/// Installs the library hooks (output, executing file name).
pub fn install_hooks() {
    php_streams::stream::set_resource_number_hook(Some(php_runtime::Resource::take_number));
    state::set_hooks(state::Hooks {
        output: Some(Box::new(|data: &[u8]| {
            let data = data.to_vec();
            if with_vm(|vm| vm.output(&data)).is_none() {
                use std::io::Write;
                let _ = std::io::stdout().write_all(&data);
            }
        })),
        executed_filename: Some(Box::new(|| {
            with_vm(|vm| vm.current_location().0.as_bytes().to_vec())
        })),
        request_body: None,
    });
}

// ---------------------------------------------------------------------------
// Value conversion
// ---------------------------------------------------------------------------

/// Converts a VM value for the library.
pub fn to_lib(v: &Value) -> SValue {
    match v.kind() {
        Kind::Undef | Kind::Null => SValue::Null,
        Kind::Bool(b) => SValue::Bool(*b),
        Kind::Int(i) => SValue::Int(*i),
        Kind::Float(f) => SValue::Float(*f),
        Kind::Str(s) => SValue::Str(s.as_bytes().to_vec()),
        Kind::Array(a) => SValue::Array(
            a.iter()
                .map(|(k, v)| {
                    let k = match k.kind() {
                        KeyRef::Int(i) => SKey::Int(*i),
                        KeyRef::Str(s) => SKey::Str(s.as_bytes().to_vec()),
                    };
                    (k, to_lib(v))
                })
                .collect(),
        ),
        Kind::Object(o) => SValue::Object {
            class: o.class_name().to_string_lossy(),
            string_value: None,
        },
        Kind::Resource(r) => match crate::res::stream_id_of(r) {
            Some(id) => SValue::Stream(id),
            None => SValue::Resource(r.handle()),
        },
        Kind::Reference(r) => to_lib(&r.get()),
    }
}

/// Converts a library value for the VM.
pub fn from_lib(v: &SValue) -> Value {
    match v {
        SValue::Null | SValue::Object { .. } | SValue::Resource(_) => Value::Null,
        SValue::Bool(b) => Value::Bool(*b),
        SValue::Int(i) => Value::Int(*i),
        SValue::Float(f) => Value::Float(*f),
        SValue::Str(s) => Value::Str(ZStr::from(s.as_slice())),
        SValue::Array(items) => {
            let mut a = ZArray::new();
            for (k, v) in items {
                match k {
                    SKey::Int(i) => a.make_mut().insert(*i, from_lib(v)),
                    SKey::Str(s) => a
                        .make_mut()
                        .insert(ArrayKey::Str(ZStr::from(s.as_slice())), from_lib(v)),
                };
            }
            Value::Array(a)
        }
        SValue::Stream(id) => crate::res::stream_value_by_id(*id).unwrap_or(Value::Null),
    }
}

/// A PHP string value from bytes.
pub fn bytes(b: impl AsRef<[u8]>) -> Value {
    Value::Str(ZStr::from(b.as_ref()))
}

/// The type name PHP prints in "must be of type X, Y given" messages.
pub fn given_type(v: &Value) -> String {
    match v.kind() {
        Kind::Undef | Kind::Null => "null".into(),
        Kind::Bool(true) => "true".into(),
        Kind::Bool(false) => "false".into(),
        Kind::Int(_) => "int".into(),
        Kind::Float(_) => "float".into(),
        Kind::Str(_) => "string".into(),
        Kind::Array(_) => "array".into(),
        Kind::Object(o) => o.class_name().to_string_lossy(),
        Kind::Resource(_) => "resource".into(),
        Kind::Reference(r) => given_type(&r.get()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[allow(unused_imports)]
    use php_runtime::{KeyOwned, KeyRef, Kind, KindMut, Owned};

    #[test]
    fn value_roundtrip() {
        let mut a = ZArray::new();
        a.make_mut().insert("k", Value::Int(3));
        a.make_mut().insert(5, bytes("x"));
        let v = Value::Array(a);
        let back = from_lib(&to_lib(&v));
        let arr = back.as_array().expect("array");
        assert!(matches!(
            arr.get_str(b"k").map(Value::kind),
            Some(Kind::Int(3))
        ));
        assert_eq!(
            arr.get_int(5).and_then(Value::as_str).map(ZStr::as_bytes),
            Some(&b"x"[..])
        );
    }

    #[test]
    fn no_vm_outside_enter() {
        assert!(!has_vm());
        assert!(with_vm(|_| ()).is_none());
    }

    /// The pending flag follows the slot: the first throw wins, taking it
    /// empties both.
    #[test]
    fn pending_flag_follows_the_slot() {
        assert!(!has_pending());
        assert!(take_pending().is_none());
        set_pending(Throw::Fatal);
        set_pending(Throw::Fatal);
        assert!(has_pending());
        assert!(pending_is_fatal());
        assert!(matches!(take_pending(), Some(Throw::Fatal)));
        assert!(!has_pending());
        assert!(!pending_is_fatal());
        assert!(take_pending().is_none());
        assert!(outermost());
    }

    /// A hook deferring its diagnostics is an enclosing operation: an
    /// operation run from it is not outermost, and the queue is kept.
    #[test]
    fn a_deferring_hook_encloses_operations() {
        assert!(outermost());
        deferring_flush(|| {
            assert!(!outermost());
            deferring_flush(|| assert!(!outermost()));
            assert!(!outermost());
        });
        assert!(outermost());
    }

    #[test]
    fn type_names() {
        assert_eq!(given_type(&Value::Null), "null");
        assert_eq!(given_type(&Value::Bool(false)), "false");
        assert_eq!(given_type(&bytes("a")), "string");
    }
}
