//! Temporary call-count instrumentation (diagnostics).
//!
//! Enabled by setting `BUZZS_CALL_STATS=1`. Counts user-function frame
//! activations and builtin handler invocations, and dumps the table to
//! stderr at process exit. Not compiled out, but each site is a single
//! `LazyLock<bool>` read when disabled.

use std::collections::HashMap;
use std::sync::LazyLock;
use std::sync::Mutex;

pub(crate) static ON: LazyLock<bool> = LazyLock::new(|| {
    if std::env::var_os("BUZZS_CALL_STATS").is_none() {
        return false;
    }
    unsafe extern "C" {
        fn atexit(f: extern "C" fn()) -> i32;
    }
    extern "C" fn dump() {
        dump_stats();
    }
    // SAFETY: registers a function that takes nothing and lives as long as
    // the program.
    unsafe { atexit(dump) };
    true
});

static COUNTS: LazyLock<Mutex<HashMap<String, u64>>> = LazyLock::new(Default::default);

pub(crate) fn note(key: String) {
    let mut m = COUNTS.lock().unwrap_or_else(|e| e.into_inner());
    *m.entry(key).or_insert(0) += 1;
}

/// Counts a builtin handler's call when the statistics are on: the test
/// in line, the counting out of line (as a call of its own, the disabled
/// test cost each builtin call ~16 instructions).
#[inline(always)]
#[allow(clippy::inline_always)] // a load and a test per builtin call
pub(crate) fn note_native(name: &[u8]) {
    if *ON {
        note_native_slow(name);
    }
}

/// Set once the statistics are known to be off.
static OFF: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// [`note_native`] of a call of `b`: one byte tested in line, neither the
/// name read nor [`ON`]'s first-use test made there.
#[inline(always)]
#[allow(clippy::inline_always)] // a load and a test per builtin call
pub(crate) fn note_builtin(b: &crate::func::Builtin) {
    if php_runtime::hint::unexpected(!OFF.load(std::sync::atomic::Ordering::Relaxed)) {
        note_builtin_slow(b);
    }
}

#[cold]
#[inline(never)]
fn note_builtin_slow(b: &crate::func::Builtin) {
    if *ON {
        note_native_slow(b.name.as_bytes());
    } else {
        OFF.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

#[cold]
#[inline(never)]
fn note_native_slow(name: &[u8]) {
    note(format!("native:{}", php_runtime::message::text(name)));
}

pub(crate) fn enabled() -> bool {
    *ON
}

pub(crate) fn note_frame(
    code: &crate::func::Handle<crate::opcode::Code>,
    kind: crate::vm::FrameKind,
) {
    let line = code
        .zend
        .get()
        .and_then(|z| z.block.ops().first())
        .map_or(0, |o| o.lineno);
    let k = match kind {
        crate::vm::FrameKind::Function => "user",
        crate::vm::FrameKind::Main => "main",
        crate::vm::FrameKind::Include => "include",
        crate::vm::FrameKind::Eval => "eval",
        crate::vm::FrameKind::Builtin => "builtin",
        crate::vm::FrameKind::ConstExpr => "constexpr",
    };
    note(format!(
        "{k}:{} @L{line} [{:p}]",
        code.filename,
        crate::func::Handle::as_ptr(code)
    ));
}

fn dump_stats() {
    let m = COUNTS.lock().unwrap_or_else(|e| e.into_inner());
    let mut rows: Vec<(&String, u64)> = m.iter().map(|(k, v)| (k, *v)).collect();
    rows.sort_by_key(|r| std::cmp::Reverse(r.1));
    eprintln!("=== BUZZS_CALL_STATS: {} distinct keys ===", rows.len());
    for (k, v) in rows {
        eprintln!("{v:>9} {k}");
    }
}
