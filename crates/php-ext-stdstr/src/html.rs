// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! `ext/standard/html.c`: `htmlspecialchars()`, `htmlentities()` and
//! their decoders, `get_html_translation_table()`.

use php_runtime::Owned;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Once;

use php_runtime::{Value, ZArray, ZStr};
use php_stdstr::error::Notices;
use php_stdstr::html;
use php_vm::ext::{Args, ModuleBuilder, VmResult};
use php_vm::Vm;

use crate::{assoc, bytes, emit, Out};

thread_local! {
    /// The charset hint of a call without `$encoding`
    /// (`get_default_charset()`) and the INI generation it was worked out
    /// for: php-src reads `PG(internal_encoding)` and `SG(default_charset)`
    /// from globals, where reading both settings here copied each into a
    /// new vector on every call. Process memory, like the INI values it
    /// mirrors (`php_memlimit::cached`).
    static DEFAULT_HINT: RefCell<(u64, Option<Rc<[u8]>>)> = const { RefCell::new((u64::MAX, None)) };
}

/// The charset hint of an `?string $encoding` argument: the argument if
/// non-empty, else `internal_encoding`, else `default_charset`
/// (`get_default_charset()`), the last two worked out once per INI
/// generation. The caller drops the hint before anything can run user
/// code (a notice's error handler may change the settings).
fn charset_hint(vm: &Vm, arg: Option<&ZStr>) -> Option<Rc<[u8]>> {
    if let Some(h) = html::effective_charset_hint(arg.map(ZStr::as_bytes), None, None) {
        return Some(Rc::from(h));
    }
    let generation = vm.ini.generation();
    DEFAULT_HINT.with(|cell| {
        let mut c = cell.borrow_mut();
        if c.0 != generation {
            let hint = html::effective_charset_hint(
                None,
                vm.ini.get("internal_encoding"),
                vm.ini.get("default_charset"),
            );
            php_memlimit::cached(|| {
                *c = (generation, hint.map(Rc::from));
            });
        }
        c.1.clone()
    })
}

fn flags(a: &Args, n: usize) -> i64 {
    if a.has(n) {
        a.int(n)
    } else {
        html::DEFAULT_FLAGS
    }
}

fn htmlspecialchars(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    warm_tables();
    let enc = a.opt(2).map(|_| a.str(2));
    let cs = charset_hint(vm, enc.as_ref());
    let double = !a.has(3) || a.bool(3);
    let input = a.zstr(0);
    // `RETURN_EMPTY_STRING()`: the interned empty string.
    if input.is_empty() {
        return Ok(Value::Str(ZStr::empty()));
    }
    let mut n = Notices::new();
    let mut out = Out::new();
    let r = html::htmlspecialchars_into(
        input.as_bytes(),
        flags(a, 1),
        cs.as_deref(),
        double,
        &mut n,
        &mut out,
    );
    drop(cs);
    let res = finish_escaped(r, out, &input);
    emit(vm, n)?;
    Ok(Value::Str(res))
}

/// `escape_html_entities()` returns the input itself when nothing needs
/// encoding (`zend_string_copy` once `html_verbatim_prefix_len()` covers
/// it all: php-src master, where 8.5 allocates a copy), found without
/// building a copy to compare; otherwise the string written.
fn finish_escaped(r: html::Escaped, out: Out, input: &ZStr) -> ZStr {
    match r {
        html::Escaped::Unchanged => ZStr::clone(input),
        html::Escaped::Written => out.finish(),
        html::Escaped::Empty => ZStr::empty(),
    }
}

fn htmlentities(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    warm_tables();
    let enc = a.opt(2).map(|_| a.str(2));
    let cs = charset_hint(vm, enc.as_ref());
    let double = !a.has(3) || a.bool(3);
    let input = a.zstr(0);
    let mut n = Notices::new();
    let mut out = Out::new();
    let r = html::htmlentities_into(
        input.as_bytes(),
        flags(a, 1),
        cs.as_deref(),
        double,
        &mut n,
        &mut out,
    );
    drop(cs);
    let res = finish_escaped(r, out, &input);
    emit(vm, n)?;
    Ok(Value::Str(res))
}

fn htmlspecialchars_decode(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    warm_tables();
    let input = a.zstr(0);
    let mut out = Out::new();
    let res = if html::htmlspecialchars_decode_into(input.as_bytes(), flags(a, 1), &mut out) {
        out.finish()
    } else {
        ZStr::clone(&input)
    };
    Ok(Value::Str(res))
}

fn html_entity_decode(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    warm_tables();
    let enc = a.opt(2).map(|_| a.str(2));
    let cs = charset_hint(vm, enc.as_ref());
    let input = a.zstr(0);
    let mut n = Notices::new();
    let mut out = Out::new();
    let changed = html::html_entity_decode_into(
        input.as_bytes(),
        flags(a, 1),
        cs.as_deref(),
        &mut n,
        &mut out,
    );
    drop(cs);
    let res = if changed {
        out.finish()
    } else {
        ZStr::clone(&input)
    };
    emit(vm, n)?;
    Ok(Value::Str(res))
}

/// Builds the entity lookup tables once per process, outside the request's
/// memory accounting (they are process memory in php-src).
fn warm_tables() {
    static WARM: Once = Once::new();
    WARM.call_once(|| php_memlimit::persistent(html::init_tables));
}

/// A translation table's arguments: table, flags and charset.
type TableKey = (i64, i64, Option<Rc<[u8]>>);

fn get_html_translation_table(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let table = if a.has(0) {
        a.int(0)
    } else {
        html::HTML_SPECIALCHARS
    };
    let enc = if a.has(2) {
        a.str(2)
    } else {
        ZStr::from("UTF-8")
    };
    thread_local! {
        /// Tables already built, by table, flags and charset: the same
        /// arguments give the same table (an array is copied on write, so
        /// the one built is handed out again). A call that reported
        /// something is not kept: its report comes with every call.
        static BUILT: RefCell<Vec<(TableKey, ZArray)>> = const { RefCell::new(Vec::new()) };
    }
    let cs = charset_hint(vm, Some(&enc));
    let fl = flags(a, 1);
    let key = (table, fl, cs.clone());
    if let Some(arr) = BUILT.with(|b| {
        b.borrow()
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, a)| a.clone())
    }) {
        return Ok(Value::Array(arr));
    }
    let mut n = Notices::new();
    let r = html::get_html_translation_table(table, fl, cs.as_deref(), &mut n);
    drop(cs);
    let quiet = n.is_empty();
    emit(vm, n)?;
    let Owned::Array(arr) =
        php_memlimit::persistent(|| assoc(r.into_iter().map(|(k, v)| (ZStr::from(k), bytes(v)))))
            .into_owned()
    else {
        return Ok(Value::Null);
    };
    if quiet {
        BUILT.with(|b| {
            let mut b = b.borrow_mut();
            // (A handful of combinations in practice.)
            if b.len() >= 16 {
                b.remove(0);
            }
            b.push((key, arr.clone()));
        });
    }
    Ok(Value::Array(arr))
}

/// Registers the `html.c` functions and constants.
pub(crate) fn register(m: &mut ModuleBuilder<'_>) {
    m.function_static("htmlspecialchars(string $string, int $flags = ENT_QUOTES | ENT_SUBSTITUTE | ENT_HTML401, ?string $encoding = null, bool $double_encode = true): string", htmlspecialchars)
        .function_static("htmlspecialchars_decode(string $string, int $flags = ENT_QUOTES | ENT_SUBSTITUTE | ENT_HTML401): string", htmlspecialchars_decode)
        .function_static("html_entity_decode(string $string, int $flags = ENT_QUOTES | ENT_SUBSTITUTE | ENT_HTML401, ?string $encoding = null): string", html_entity_decode)
        .function_static("htmlentities(string $string, int $flags = ENT_QUOTES | ENT_SUBSTITUTE | ENT_HTML401, ?string $encoding = null, bool $double_encode = true): string", htmlentities)
        .function_static("get_html_translation_table(int $table = HTML_SPECIALCHARS, int $flags = ENT_QUOTES | ENT_SUBSTITUTE | ENT_HTML401, string $encoding = \"UTF-8\"): array", get_html_translation_table);
    for (name, v) in [
        ("HTML_SPECIALCHARS", html::HTML_SPECIALCHARS),
        ("HTML_ENTITIES", html::HTML_ENTITIES),
        ("ENT_COMPAT", html::ENT_COMPAT),
        ("ENT_QUOTES", html::ENT_QUOTES),
        ("ENT_NOQUOTES", html::ENT_NOQUOTES),
        ("ENT_IGNORE", html::ENT_IGNORE),
        ("ENT_SUBSTITUTE", html::ENT_SUBSTITUTE),
        ("ENT_DISALLOWED", html::ENT_DISALLOWED),
        ("ENT_HTML401", html::ENT_HTML401),
        ("ENT_XML1", html::ENT_XML1),
        ("ENT_XHTML", html::ENT_XHTML),
        ("ENT_HTML5", html::ENT_HTML5),
    ] {
        m.constant(name, Value::Int(v));
    }
}
