// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! `Locale` (all static) and the `locale_*()` functions.

use php_intl::locale::{self as lib, LookupEntry, Subtag};
use php_intl::Result;
use php_runtime::{KeyRef, Owned};
use php_runtime::{Value, ZArray, ZStr};
use php_vm::ext::{Args, NativeFn, VmResult};
use php_vm::Vm;

use crate::core::{self, s};

/// Lossy UTF-8 view of a string argument.
pub(crate) fn text(z: &ZStr) -> String {
    String::from_utf8_lossy(z.as_bytes()).into_owned()
}

/// A `Z_PARAM_PATH` argument: rejects NUL bytes (0-based `n`).
pub(crate) fn path(vm: &mut Vm, a: &Args, n: usize) -> VmResult<String> {
    let z = a.str(n);
    if z.as_bytes().contains(&0) {
        return Err(core::value_error(
            vm,
            a,
            n + 1,
            "must not contain any null bytes",
        ));
    }
    Ok(text(&z))
}

/// A `Z_PARAM_PATH_OR_NULL` argument.
pub(crate) fn opt_path(vm: &mut Vm, a: &Args, n: usize) -> VmResult<Option<String>> {
    match a.opt(n).map(Value::into_owned) {
        Some(Owned::Str(z)) => {
            if z.as_bytes().contains(&0) {
                return Err(core::value_error(
                    vm,
                    a,
                    n + 1,
                    "must not contain any null bytes",
                ));
            }
            Ok(Some(text(&z)))
        }
        _ => Ok(None),
    }
}

/// Common tail: `Ok(Some(s))` → string, `Ok(None)` → `none`, `Err` →
/// intl error then `fail`.
fn finish(
    vm: &mut Vm,
    a: &Args,
    r: Result<Option<String>>,
    none: Value,
    fail: Value,
) -> VmResult<Value> {
    match r {
        Ok(Some(v)) => Ok(s(v)),
        Ok(None) => Ok(none),
        Err(e) => core::fail_with(vm, a, None, e, 0, fail),
    }
}

fn get_default(_vm: &mut Vm, _a: &mut Args) -> VmResult<Value> {
    core::reset_global();
    Ok(s(lib::get_default()))
}

fn set_default(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    core::reset_global();
    let z = a.str(0);
    if z.as_bytes().contains(&0) {
        return Err(core::value_error(
            vm,
            a,
            1,
            "must not contain any null bytes",
        ));
    }
    let v = lib::set_default_value(&text(&z));
    crate::set_default_locale_ini(vm, &v);
    Ok(Value::Bool(true))
}

fn getter(vm: &mut Vm, a: &Args, f: fn(&str) -> Result<Option<String>>) -> VmResult<Value> {
    core::reset_global();
    let loc = path(vm, a, 0)?;
    let r = f(&loc);
    finish(vm, a, r, Value::Null, Value::Null)
}

fn primary_language(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    getter(vm, a, lib::get_primary_language)
}

fn script(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    getter(vm, a, lib::get_script)
}

fn region(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    getter(vm, a, lib::get_region)
}

fn canonicalize(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    getter(vm, a, lib::canonicalize)
}

fn keywords(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    core::reset_global();
    let loc = path(vm, a, 0)?;
    match lib::get_keywords(&loc) {
        Ok(Some(kw)) => {
            let mut arr = ZArray::new();
            for (k, v) in kw {
                arr.make_mut().insert(ZStr::from(k), s(v));
            }
            Ok(Value::Array(arr))
        }
        Ok(None) => Ok(Value::Null),
        Err(e) => core::fail_with(vm, a, None, e, 0, Value::Bool(false)),
    }
}

type DisplayFn = fn(&str, Option<&str>) -> Result<Option<String>>;

fn display(vm: &mut Vm, a: &Args, f: DisplayFn) -> VmResult<Value> {
    core::reset_global();
    let loc = path(vm, a, 0)?;
    let disp = opt_path(vm, a, 1)?;
    let r = f(&loc, disp.as_deref());
    finish(vm, a, r, Value::Bool(false), Value::Bool(false))
}

fn display_name(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    display(vm, a, lib::get_display_name)
}

fn display_language(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    display(vm, a, lib::get_display_language)
}

fn display_script(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    display(vm, a, lib::get_display_script)
}

fn display_region(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    display(vm, a, lib::get_display_region)
}

fn display_variant(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    display(vm, a, lib::get_display_variant)
}

fn display_keyword(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    core::reset_global();
    let kw = path(vm, a, 0)?;
    let disp = opt_path(vm, a, 1)?;
    let r = lib::get_display_keyword(&kw, disp.as_deref()).map(Some);
    finish(vm, a, r, Value::Bool(false), Value::Bool(false))
}

fn display_keyword_value(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    core::reset_global();
    let loc = path(vm, a, 0)?;
    let kw = path(vm, a, 1)?;
    let disp = opt_path(vm, a, 2)?;
    let r = lib::get_display_keyword_value(&loc, &kw, disp.as_deref()).map(Some);
    finish(vm, a, r, Value::Bool(false), Value::Bool(false))
}

/// `Locale::COMPOSE_ADD_KEYWORDS`.
const COMPOSE_ADD_KEYWORDS: i64 = 1;

/// A `composeLocale()` element: key, list value, string value.
type ComposeEntry = (String, Option<Vec<Option<String>>>, Option<String>);

fn compose(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    core::reset_global();
    let arr = a.array(0);
    let flags = a.int(1);
    if flags & !COMPOSE_ADD_KEYWORDS != 0 {
        return Err(core::value_error(
            vm,
            a,
            2,
            "must be 0 or Locale::COMPOSE_ADD_KEYWORDS",
        ));
    }
    let keywords: Option<Vec<lib::KeywordEntry>> = (flags != 0).then(|| {
        arr.iter()
            .filter_map(|(k, v)| match k.kind() {
                KeyRef::Int(_) => None,
                KeyRef::Str(z) => Some((
                    text(z),
                    match v.deref().into_owned() {
                        Owned::Str(z) => Some(text(&z)),
                        _ => None,
                    },
                )),
            })
            .collect()
    });
    // Materialise the string views first (the closure borrows them).
    let mut entries: Vec<ComposeEntry> = Vec::new();
    for (k, v) in &arr {
        let key = match k.kind() {
            KeyRef::Int(i) => i.to_string(),
            KeyRef::Str(z) => text(z),
        };
        match v.deref().into_owned() {
            Owned::Str(z) => entries.push((key, None, Some(text(&z)))),
            Owned::Array(items) => {
                let list = items
                    .values()
                    .map(|x| match x.deref().into_owned() {
                        Owned::Str(z) => Some(text(&z)),
                        _ => None,
                    })
                    .collect();
                entries.push((key, Some(list), None));
            }
            _ => entries.push((key, None, None)),
        }
    }
    let get = |key: &str| -> Option<Subtag<'_>> {
        let (_, list, st) = entries.iter().find(|e| e.0 == key)?;
        Some(match (list, st) {
            (_, Some(s)) => Subtag::Str(s.as_str()),
            (Some(l), None) => Subtag::List(l.iter().map(Option::as_deref).collect()),
            (None, None) => Subtag::Other,
        })
    };
    let r = lib::compose(arr.len(), &get, keywords.as_deref()).map(Some);
    finish(vm, a, r, Value::Bool(false), Value::Bool(false))
}

fn pairs_to_array(p: Vec<(String, String)>) -> Value {
    let mut arr = ZArray::new();
    for (k, v) in p {
        arr.make_mut().insert(ZStr::from(k), s(v));
    }
    Value::Array(arr)
}

fn parse(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    core::reset_global();
    let loc = path(vm, a, 0)?;
    match lib::parse(&loc) {
        Ok(p) => Ok(pairs_to_array(p)),
        Err(e) => core::fail_with(vm, a, None, e, 0, Value::Null),
    }
}

fn all_variants(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    core::reset_global();
    let loc = path(vm, a, 0)?;
    match lib::get_all_variants(&loc) {
        Ok(v) => {
            let mut arr = ZArray::new();
            for x in v {
                let _ = arr.make_mut().push(s(x));
            }
            Ok(Value::Array(arr))
        }
        Err(e) => core::fail_with(vm, a, None, e, 0, Value::Null),
    }
}

fn filter_matches(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    core::reset_global();
    let tag = path(vm, a, 0)?;
    let range = path(vm, a, 1)?;
    match lib::filter_matches(&tag, &range, a.bool(2)) {
        Ok(b) => Ok(Value::Bool(b)),
        Err(e) => core::fail_with(vm, a, None, e, 0, Value::Bool(false)),
    }
}

fn entries(arr: &ZArray) -> Vec<Option<ZStr>> {
    arr.values()
        .map(|v| match v.deref().into_owned() {
            Owned::Str(z) => Some(z),
            _ => None,
        })
        .collect()
}

fn as_lookup(e: &[Option<ZStr>]) -> Vec<LookupEntry<'_>> {
    e.iter()
        .map(|x| match x {
            Some(z) => LookupEntry::Str(z.as_bytes()),
            None => LookupEntry::NonString,
        })
        .collect()
}

fn lookup(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    core::reset_global();
    let list = entries(&a.array(0));
    let range = path(vm, a, 1)?;
    let fallback = opt_path(vm, a, 3)?;
    let r = lib::lookup(&as_lookup(&list), &range, a.bool(2), fallback.as_deref());
    finish(vm, a, r, Value::Null, Value::Null)
}

/// `icu::Locale(name).isBogus()`: `uloc_getName()` fails or the language
/// field does not fit ICU's 12-byte buffer.
fn is_bogus_locale(name: &[u8]) -> bool {
    let name = String::from_utf8_lossy(name);
    match php_intl::sys::loc::name(&name) {
        Err(_) => true,
        Ok(full) => full
            .split(['_', '-', '@', '.'])
            .next()
            .is_some_and(|l| l.len() >= 12),
    }
}

fn accept_from_http(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    // `PHP_INTL_FUNCTION_WITH_ERROR_RESET`: the reset precedes argument
    // parsing (the parameters are `@unchecked`, see `registry::sig_override`).
    core::reset_global();
    let header = core::zpp_string(vm, a, 0)?;
    let available = core::zpp_array_or_null(vm, a, 1)?;
    // The per-element checks of php-src, including the bogus-locale one.
    if let Some(arr) = &available {
        for v in arr.values() {
            match v.deref().into_owned() {
                Owned::Str(z)
                    if !z.as_bytes().contains(&0)
                        && z.len() <= php_intl::common::INTL_MAX_LOCALE_LEN =>
                {
                    if is_bogus_locale(z.as_bytes()) {
                        return Err(core::value_error(
                            vm,
                            a,
                            2,
                            "must only contain valid locales",
                        ));
                    }
                }
                _ => break,
            }
        }
    }
    let avail = available.as_ref().map(entries);
    let view = avail.as_deref().map(as_lookup);
    let r = lib::accept_from_http(header.as_bytes(), view.as_deref());
    finish(vm, a, r, Value::Bool(false), Value::Bool(false))
}

fn iso3_language(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    core::reset_global();
    Ok(s(php_intl::sys::loc::iso3_language(&path(vm, a, 0)?)))
}

fn iso3_country(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    core::reset_global();
    Ok(s(php_intl::sys::loc::iso3_country(&path(vm, a, 0)?)))
}

/// `locale_return_iso_codes()`.
fn code_array(codes: Vec<String>) -> Value {
    let mut arr = ZArray::new();
    for code in codes {
        let _ = arr.make_mut().push(s(code));
    }
    Value::Array(arr)
}

fn iso_languages(_vm: &mut Vm, _a: &mut Args) -> VmResult<Value> {
    core::reset_global();
    Ok(code_array(php_intl::sys::loc::iso_languages()))
}

fn iso_countries(_vm: &mut Vm, _a: &mut Args) -> VmResult<Value> {
    core::reset_global();
    Ok(code_array(php_intl::sys::loc::iso_countries()))
}

fn is_rtl(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    core::reset_global();
    let loc = path(vm, a, 0)?;
    Ok(Value::Bool(lib::is_right_to_left(&loc)))
}

fn subtags(vm: &mut Vm, a: &Args, f: fn(&str) -> Result<String>) -> VmResult<Value> {
    core::reset_global();
    let loc = path(vm, a, 0)?;
    let r = f(&loc).map(Some);
    finish(vm, a, r, Value::Bool(false), Value::Bool(false))
}

fn add_likely(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    subtags(vm, a, lib::add_likely_subtags)
}

fn minimize(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    subtags(vm, a, lib::minimize_subtags)
}

/// Handlers by stub key.
pub(crate) fn handlers() -> Vec<(&'static str, NativeFn)> {
    vec![
        ("Locale::getDefault", get_default),
        ("Locale::setDefault", set_default),
        ("Locale::getPrimaryLanguage", primary_language),
        ("Locale::getScript", script),
        ("Locale::getRegion", region),
        ("Locale::getISO3Language", iso3_language),
        ("Locale::getISO3Country", iso3_country),
        ("Locale::getISOLanguages", iso_languages),
        ("Locale::getISOCountries", iso_countries),
        ("Locale::getKeywords", keywords),
        ("Locale::getDisplayScript", display_script),
        ("Locale::getDisplayRegion", display_region),
        ("Locale::getDisplayName", display_name),
        ("Locale::getDisplayLanguage", display_language),
        ("Locale::getDisplayVariant", display_variant),
        ("Locale::getDisplayKeyword", display_keyword),
        ("Locale::getDisplayKeywordValue", display_keyword_value),
        ("Locale::composeLocale", compose),
        ("Locale::parseLocale", parse),
        ("Locale::getAllVariants", all_variants),
        ("Locale::filterMatches", filter_matches),
        ("Locale::lookup", lookup),
        ("Locale::canonicalize", canonicalize),
        ("Locale::acceptFromHttp", accept_from_http),
        ("Locale::isRightToLeft", is_rtl),
        ("Locale::addLikelySubtags", add_likely),
        ("Locale::minimizeSubtags", minimize),
    ]
}
