// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Builtin functions and classes.

pub mod classbuilder;
pub(crate) mod core;
pub(crate) use core::assert_ini;
pub(crate) mod dump;
pub(crate) mod headers;
pub(crate) mod info;
pub(crate) mod serial;
pub(crate) use self::core::enum_methods;
mod array;
mod classes;
mod math;
mod output;
pub mod sig;
mod string;
pub(crate) mod util;
mod var;

use crate::func::{flags, Builtin, BuiltinFn, Func};
use crate::vm::Vm;
use php_runtime::Kind;
use php_runtime::{Value, ZStr};
use std::collections::HashMap;
use std::rc::Rc;

/// Per-request state of builtin extensions.
#[derive(Debug, Default)]
pub struct ExtState {
    /// `__COMPILER_HALT_OFFSET__` per file.
    pub halt_offsets: HashMap<ZStr, i64>,
    /// Random number generator globals (`mt_rand`, `rand`, `lcg_value`).
    pub random: Option<php_random::RandomGlobals>,
    /// `ASSERTG(callback)` (`ext/standard/assert.c`): the callback set by
    /// `assert_options(ASSERT_CALLBACK)` or a runtime `assert.callback`
    /// change; `None` (`IS_UNDEF`) falls back to the startup INI value.
    pub assert_callback: Option<Value>,
    /// The JIT auto-globals still armed (`CG(auto_globals)`).
    pub(crate) auto_globals: crate::auto_globals::AutoGlobals,
}

impl ExtState {
    /// Resets per-request state in place without memcpying a 2.7 KiB
    /// `Option<RandomGlobals>` when `random` is already `None`.
    pub fn reset(&mut self) {
        self.halt_offsets.clear();
        if self.random.is_some() {
            self.random = None;
        }
        self.assert_callback = None;
        self.auto_globals = crate::auto_globals::AutoGlobals::default();
    }
}

/// Registers a builtin function from a stub signature.
pub(crate) fn reg(vm: &mut Vm, sig: &'static str, f: BuiltinFn) -> ZStr {
    let (lc, is_new) = insert_builtin(vm, sig, None, f);
    if is_new {
        info::note_new_function(&lc);
    }
    lc
}

/// [`reg`] for a signature built at run time.
pub(crate) fn reg_dynamic(vm: &mut Vm, sig: &str, f: BuiltinFn) -> ZStr {
    let (lc, is_new) = insert_builtin(vm, "", Some(sig), f);
    if is_new {
        info::note_new_function(&lc);
    }
    lc
}

/// [`reg`] for the extension API: attributes the function to `module` in
/// the same registry update that records the new key for Reflection.
pub(crate) fn reg_module(
    vm: &mut Vm,
    sig: &'static str,
    f: BuiltinFn,
    module: &'static str,
) -> ZStr {
    let (lc, is_new) = insert_builtin(vm, sig, None, f);
    info::note_function(&lc, module, is_new);
    lc
}

/// [`reg_module`] for a signature built at run time.
pub(crate) fn reg_module_dynamic(
    vm: &mut Vm,
    sig: &str,
    f: BuiltinFn,
    module: &'static str,
) -> ZStr {
    let (lc, is_new) = insert_builtin(vm, "", Some(sig), f);
    info::note_function(&lc, module, is_new);
    lc
}

/// Inserts the builtin function of stub signature `sig`; returns its
/// lower-case name (the table key) and whether the name was new. Only the
/// name and flags are scanned now; the rest of the signature is parsed on
/// first use (from `sig`, or from `owned` when the text is not static).
fn insert_builtin(
    vm: &mut Vm,
    sig: &'static str,
    owned: Option<&str>,
    f: BuiltinFn,
) -> (ZStr, bool) {
    let text = owned.unwrap_or(sig);
    let s = sig::sig_head(text);
    let mut fl = 0;
    if s.variadic {
        fl |= flags::VARIADIC;
    }
    if s.by_ref_return {
        fl |= flags::RETURN_REF;
    }
    let name = ZStr::from(s.name);
    // Shares `name`'s buffer when it is already lower case, as method
    // names do (`ClassBuilder::register`).
    let lc = name.to_ascii_lowercase();
    fl |= crate::special::frameless_flags(lc.as_bytes());
    let b = match owned {
        Some(t) => Builtin::from_stub(name, t, fl, f),
        None => Builtin::from_static_stub(name, sig, fl, f),
    };
    let is_new = vm
        .functions
        .insert(lc.clone(), Func::Builtin(Rc::new(b)))
        .is_none();
    crate::func::bump_func_table_version();
    vm.internal_fn_gen += 1;
    (lc, is_new)
}

/// Registers an alias for an existing function.
pub(crate) fn alias(vm: &mut Vm, alias: &str, target: &str) {
    if let Some(Func::Builtin(b)) = vm.functions.get(&ZStr::from(target)).cloned() {
        let nb = b.renamed(ZStr::from(alias));
        let lc = ZStr::from(alias.to_ascii_lowercase());
        vm.internal_fn_gen += 1;
        if vm
            .functions
            .insert(lc.clone(), Func::Builtin(Rc::new(nb)))
            .is_none()
        {
            info::note_new_function(&lc);
        }
        crate::func::bump_func_table_version();
    }
}

/// Registers every builtin function and class.
pub(crate) fn register_all(vm: &mut Vm) {
    classes::register(vm);
    crate::weakref::register(vm);
    core::register(vm);
    crate::gc::register(vm);
    headers::register(vm);
    var::register(vm);
    output::register(vm);
    string::register(vm);
    array::register(vm);
    math::register(vm);
    info::register(vm);
}

/// Registers what the bare VM (`Vm::new`) has on top of [`register_all`]:
/// ext/standard's `count()` and `sizeof()`, which the SAPIs get from the
/// php-ext-stdarr extension instead.
pub(crate) fn register_bare(vm: &mut Vm) {
    array::register_bare_count(vm);
    array::register_bare_array_fns(vm);
}

/// Defines a constant.
pub(crate) fn constant(vm: &mut Vm, name: &str, v: Value) {
    let n = ZStr::from(name);
    // Keyed by the canonical name, as `zend_register_constant()` keys it;
    // the declared spelling is kept for display.
    let key = crate::classlink::constant_table_key(&n);
    if vm.constants.insert(key.clone(), v).is_none() {
        if key != n {
            vm.const_names.insert(key.clone(), n.clone());
        }
        info::note_new_constant(&key);
    }
}

/// The error log timestamp, `php_format_date("d-M-Y H:i:s e", time(), 1)`
/// (`php_log_err_with_severity`, main/main.c): the date extension's
/// `date()` in the default timezone, or UTC without it.
#[cold]
pub(crate) fn log_time_string(vm: &mut Vm) -> String {
    let date = ZStr::from("date");
    if matches!(vm.functions.get(&date), Some(Func::Builtin(_))) {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0));
        if let Ok(Kind::Str(s)) = vm
            .call_value(
                &Value::Str(date),
                vec![Value::from("d-M-Y H:i:s e"), Value::Int(secs)],
            )
            .as_ref()
            .map(Value::kind)
        {
            return s.to_string_lossy();
        }
    }
    time_now_string()
}

/// The current time formatted like PHP's error log (`d-M-Y H:i:s UTC`).
pub(crate) fn time_now_string() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let days = secs / 86400;
    let rem = secs % 86400;
    let (y, m, d) = civil_from_days(i64::try_from(days).unwrap_or(0));
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    format!(
        "{:02}-{}-{} {:02}:{:02}:{:02} UTC",
        d,
        MONTHS[usize::try_from(m - 1).unwrap_or(0)],
        y,
        rem / 3600,
        (rem / 60) % 60,
        rem % 60
    )
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}
