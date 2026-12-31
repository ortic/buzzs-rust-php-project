// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Request shutdown (`RSHUTDOWN`) and the `session_shutdown` user shutdown
//! function registered by `session_set_save_handler($handler)`.

use php_runtime::Kind;
use php_runtime::{RuntimeError, Value};
use php_session::SessionHost;
use php_vm::{Throw, Vm};

use crate::host::{set_phase, with_host, Phase};

/// The function the `session_shutdown` entry calls.
const REGISTER_SHUTDOWN: &str = "session_register_shutdown";

fn is_session_shutdown(cb: &Value) -> bool {
    matches!(cb.kind(), Kind::Str(s) if s.as_bytes().eq_ignore_ascii_case(REGISTER_SHUTDOWN.as_bytes()))
}

/// `register_user_shutdown_function("session_shutdown", …)`: replaces an
/// existing entry in place, or appends one.
pub(crate) fn register(vm: &mut Vm) {
    let entry = (Value::string(REGISTER_SHUTDOWN), Vec::new());
    if let Some(slot) = vm
        .shutdown_functions
        .iter_mut()
        .find(|(cb, _)| is_session_shutdown(cb))
    {
        *slot = entry;
    } else {
        vm.shutdown_functions.push(entry);
    }
}

/// `remove_user_shutdown_function("session_shutdown")`.
pub(crate) fn remove(vm: &mut Vm) {
    vm.shutdown_functions
        .retain(|(cb, _)| !is_session_shutdown(cb));
}

/// `append_user_shutdown_function()` calling `session_write_close()`.
pub(crate) fn append_write_close(vm: &mut Vm) {
    vm.shutdown_functions
        .push((Value::string("session_write_close"), Vec::new()));
}

/// The `RSHUTDOWN` hook: writes and closes an active session, frees the
/// user handlers and restores the directives changed at runtime.
pub(crate) fn request_shutdown(vm: &mut Vm) {
    // php_request_shutdown() ends all output buffers (step 3) before the
    // modules' RSHUTDOWN (step 7): the URL rewriter must see the final
    // output and session warnings are written unbuffered.
    php_support::output::end_all(vm);
    set_phase(Phase::Shutdown);
    let bailouts = vm.bailouts;
    let err = with_host(vm, |h| {
        let r = php_session::request_shutdown(h);
        // (The values a session starts with last until the next change.)
        php_memlimit::with_script(|| php_session::ini::deactivate(h));
        // The next request's body is parsed before its `RINIT`, with
        // `PG(modules_activated)` off (a VM that serves several requests:
        // mod_php).
        h.session().set_modules_activated(false);
        let late = h.state().take_exception();
        r.err().or(late)
    });
    // The handlers run in a `zend_try` each: a fatal error in one ends only
    // it. One in a destructor or a `stream_close()` of the session's data
    // ends the process ([`Vm::bailouts`], GHSA-g3vh-838c-65v7), `exit()`
    // there included.
    if matches!(err, Some(RuntimeError::Fatal(_))) && vm.bailouts == bailouts {
        vm.bailouts += 1;
    }
    crate::headers::reset();
    crate::rewrite::request_shutdown(vm);
    if let Some(e) = err {
        report(vm, e);
    }
}

/// Between two clients of a worker script nothing of the first one's
/// session may be left: not `$_SESSION`, the ID, `SID`, nor the variables
/// the URL rewriter adds.
pub(crate) fn worker_request(vm: &mut Vm, phase: php_vm::ext::WorkerPhase) {
    if phase != php_vm::ext::WorkerPhase::End {
        return;
    }
    let err = with_host(vm, |h| {
        php_session::worker_request_end(h);
        h.state().take_exception()
    });
    crate::forget_sid(vm);
    crate::headers::reset();
    crate::urlscan::request_shutdown();
    if let Some(e) = err {
        report(vm, e);
    }
}

/// Reports an exception that escaped a save handler during shutdown, where
/// no PHP frame can catch it (`zend_exception_error` → "Uncaught …").
fn report(vm: &mut Vm, e: RuntimeError) {
    let t = crate::host::to_throw(vm, e);
    if let Throw::Exception(o) = t {
        vm.report_uncaught(&o);
    }
}
