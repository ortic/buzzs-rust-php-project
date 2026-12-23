// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! The `preg_*` functions (the `PHP_FUNCTION`s of `ext/pcre/php_pcre.c`).

use php_runtime::{KeyOwned, Kind, KindMut, Owned};
use std::cell::Cell;

use php_pcre::{limit_from_php, MatchConfig, MatchFailure, PregError, Regex, Replacement};
use php_runtime::{ArrayKey, HashTable, Value, ZArray, ZStr};
use php_vm::ext::{Args, ModuleBuilder, Throw, VmResult};
use php_vm::vm::PendingCall;
use php_vm::Vm;

use crate::convert::{
    match_all_flat_table, match_all_named_table, match_all_plain, match_all_plain_table,
    named_subpats_table, named_subpats_table_with, split_spans_to_zarray, to_zarray,
    unnamed_subpats, unnamed_subpats_table,
};
use crate::memory;
use crate::state;

/// Registers the functions of the extension.
pub(crate) fn register(m: &mut ModuleBuilder<'_>) {
    m.function_static(
        "preg_match(string $pattern, string $subject, &$matches = null, int $flags = 0, int $offset = 0): int|false",
        preg_match,
    )
    .function_static(
        "preg_match_all(string $pattern, string $subject, &$matches = null, int $flags = 0, int $offset = 0): int|false",
        preg_match_all,
    )
    .function_static(
        "preg_replace(string|array $pattern, string|array $replacement, string|array $subject, int $limit = -1, &$count = null): string|array|null",
        preg_replace,
    )
    .function_static(
        "preg_filter(string|array $pattern, string|array $replacement, string|array $subject, int $limit = -1, &$count = null): string|array|null",
        preg_filter,
    )
    .function_static(
        "preg_replace_callback(string|array $pattern, callable $callback, string|array $subject, int $limit = -1, &$count = null, int $flags = 0): string|array|null",
        preg_replace_callback,
    )
    .function_static(
        "preg_replace_callback_array(array $pattern, string|array $subject, int $limit = -1, &$count = null, int $flags = 0): string|array|null",
        preg_replace_callback_array,
    )
    .function_static(
        "preg_split(string $pattern, string $subject, int $limit = -1, int $flags = 0): array|false",
        preg_split,
    )
    .function_static(
        "preg_quote(string $str, ?string $delimiter = null): string",
        preg_quote,
    )
    .function_static(
        "preg_grep(string $pattern, array $array, int $flags = 0): array|false",
        preg_grep,
    )
    .function_static("preg_last_error(): int", preg_last_error)
    .function_static("preg_last_error_msg(): string", preg_last_error_msg);
}

/// The configuration the last [`state::compile`] synchronised.
fn config() -> php_pcre::MatchConfig {
    state::with(|p| p.config())
}

// ---------------------------------------------------------------------------
// preg_match / preg_match_all
// ---------------------------------------------------------------------------

fn preg_match(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    do_match(vm, a, false)
}

fn preg_match_all(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    do_match(vm, a, true)
}

/// `php_do_pcre_match()`.
///
/// Matching first records only capture offsets; the size of the PHP array
/// they imply is reserved against `memory_limit` before any capture is
/// copied, so an oversized result raises PHP's "Allowed memory size"
/// fatal instead of being built.
fn do_match(vm: &mut Vm, a: &Args, global: bool) -> VmResult<Value> {
    // Read in place (`Z_PARAM_STR`): no copy of either string handle.
    let pattern = a.zstr(0);
    let subject = a.zstr(1);
    let capture = a.has(2);
    let flags = a.int(3);
    let offset = a.int(4);
    let Some((re, cfg)) = state::compile_and_config(vm, &pattern, &subject)? else {
        return Ok(Value::Bool(false));
    };
    if global && capture {
        memory::precheck_match_all(vm, &re, &cfg, subject.as_bytes())?;
    }
    if !global && flags == 0 && offset == 0 && (!capture || re.name_count() == 0) {
        // The common `preg_match()`: its one match is read straight from
        // the PCRE2 ovector, with no recorded copy of it.
        let num_subpats = re.capture_count() + 1;
        let utf = re.is_utf();
        let mut thrown = None;
        let found = php_pcre::match_first(&re, &cfg, subject.as_bytes(), capture, |m| {
            match (m.mark().is_none()
                && php_memlimit::would_fit(
                    (m.count() + re.name_count() + 2) * (subject.len() + 64) + 512,
                ))
            .then_some(Ok(()))
            .unwrap_or_else(|| memory::check(vm, memory::match_size(&m, &re, 0)))
            {
                Ok(()) => Some(unnamed_subpats(m, num_subpats, 0, utf)),
                Err(t) => {
                    thrown = Some(t);
                    None
                }
            }
        });
        if let Some(found) = found {
            if let Some(t) = thrown {
                return Err(t);
            }
            let matches = if capture {
                Some(if let Some(m) = found.visited.flatten() {
                    m
                } else {
                    memory::check(vm, 0)?;
                    ZArray::from(HashTable::new())
                })
            } else {
                None
            };
            if found.subject_valid_utf8 {
                state::remember_valid_utf8(&subject);
            }
            state::set_last_error(found.last_error);
            if let Some(m) = matches {
                a.set_ref(2, Value::Array(m));
            }
            return match found.result {
                Ok(n) => Ok(Value::Int(i64::try_from(n).unwrap_or(i64::MAX))),
                Err(_) => Ok(Value::Bool(false)),
            };
        }
    }
    let spans = if global {
        php_pcre::match_all_spans(&re, &cfg, subject.as_bytes(), capture, flags, offset)
    } else {
        php_pcre::match_one_spans(&re, &cfg, subject.as_bytes(), capture, flags, offset)
    };
    if capture {
        memory::check(vm, memory::spans_size(&spans, &re, global, flags))?;
    }
    // `$matches` is `None` when PHP leaves the variable untouched (only for
    // an invalid offset). The common single match without named groups is
    // built straight from the offsets; everything else goes through
    // `php-pcre`'s general array model.
    let (result, last_error, warning, valid_utf8, matches) =
        if !global && (!capture || re.name_count() == 0) {
            // Read in place: no array (`$matches` not passed) or an
            // unnamed single match built straight from its offsets.
            let result = spans.result();
            let matches = (capture && result != Err(MatchFailure::InvalidOffset)).then(|| {
                spans.matches().next().map_or_else(
                    || ZArray::from(HashTable::new()),
                    |m| unnamed_subpats(m, re.capture_count() + 1, flags, re.is_utf()),
                )
            });
            (
                result,
                spans.last_error(),
                spans.warning(),
                spans.subject_valid_utf8(),
                matches,
            )
        } else if !capture || (spans.is_recorded() && re.name_count() == 0 && !spans.has_marks()) {
            // No `$matches`, or a plain list of matches (no named groups
            // or marks): read the recorded offsets in place.
            let matches = capture.then(|| {
                match_all_plain(
                    &spans,
                    subject.as_bytes(),
                    re.capture_count() + 1,
                    flags,
                    re.is_utf(),
                )
            });
            (
                spans.result(),
                spans.last_error(),
                spans.warning(),
                spans.subject_valid_utf8(),
                matches,
            )
        } else {
            let out = spans.into_outcome();
            let matches = out
                .matches
                .filter(|_| capture)
                .map(|m| to_zarray(m, re.is_utf()));
            (
                out.result,
                out.last_error,
                out.warning,
                out.subject_valid_utf8,
                matches,
            )
        };
    if valid_utf8 {
        state::remember_valid_utf8(&subject);
    }
    if let Some(e) = last_error {
        state::set_last_error(e);
    }
    if let Some(m) = matches {
        a.set_ref(2, Value::Array(m));
    }
    if let Some(w) = warning {
        vm.php_warning(w)?;
    }
    match result {
        Ok(n) => Ok(Value::Int(i64::try_from(n).unwrap_or(i64::MAX))),
        Err(MatchFailure::InvalidFlags) => Err(a.value_error(vm, 4, "must be a PREG_* constant")),
        Err(MatchFailure::InvalidOffset) => {
            Err(a.value_error(vm, 5, &format!("must be greater than {}", i64::MIN)))
        }
        Err(MatchFailure::Failed) => Ok(Value::Bool(false)),
    }
}

/// What [`match_in_place`] built, before it changes anything.
struct InPlace {
    matches: HashTable,
    result: Value,
    last_error: Option<PregError>,
    valid_utf8: bool,
}

/// [`php_vm::ext::PregMatchInPlaceFn`]: `preg_match($pattern, $subject,
/// $matches)` / `preg_match_all(...)` (no flags, no offset) of a plain
/// variable, matched and stored in place: `slot` is the variable. Declines
/// (`None`, nothing changed, the framed call runs) unless the pattern is
/// cached under the C locale with current settings, has no `(*MARK)` in a
/// `preg_match_all()`, and no `memory_limit` overrun is in sight, and the
/// old value of the variable drops without running PHP code. Named groups
/// are answered: each has its name key just before its numeric one.
pub(crate) fn match_in_place(
    pattern: &ZStr,
    subject: &ZStr,
    global: bool,
    flags: i64,
    offset: i64,
    slot: &mut Value,
) -> Option<Value> {
    if state::config_stale() || !state::ctype_is_c() || !drops_quietly(slot.as_opt(), 0) {
        return None;
    }
    let utf_known = state::known_valid_utf8(subject);
    let built = state::try_with_ref(|p| {
        let re = p.cached_ref(pattern.as_bytes(), pattern.hash_value())?;
        let cfg = p.config().with_known_valid_utf8(utf_known);
        if global {
            if flags != 0 || offset != 0 {
                return None;
            }
            in_place_all(re, &cfg, subject)
        } else if flags == 0 && offset == 0 {
            in_place_first(re, &cfg, subject)
        } else {
            in_place_first_with(re, &cfg, subject, flags, offset)
        }
    })??;
    if built.valid_utf8 {
        state::remember_valid_utf8(subject);
    }
    if let Some(e) = built.last_error {
        state::set_last_error(e);
    }
    store_table(slot, built.matches);
    Some(built.result)
}

/// [`php_vm::ext::PregMatch2InPlaceFn`]: `preg_match($pattern, $subject)`
/// without `$matches` (`ZEND_FRAMELESS_ICALL_2`), for a cached compiled
/// pattern under the C locale with current settings.
pub(crate) fn match2_in_place(pattern: &ZStr, subject: &ZStr) -> Option<Value> {
    if state::config_stale() || !state::ctype_is_c() {
        return None;
    }
    let utf_known = state::known_valid_utf8(subject);
    let built = state::try_with_ref(|p| {
        let re = p.cached_ref(pattern.as_bytes(), pattern.hash_value())?;
        let cfg = p.config().with_known_valid_utf8(utf_known);
        let found = php_pcre::match_first(re, &cfg, subject.as_bytes(), false, |_| ())?;
        let Ok(n) = found.result else {
            return None;
        };
        Some((
            Value::Int(i64::try_from(n).unwrap_or(i64::MAX)),
            found.last_error,
            found.subject_valid_utf8,
        ))
    })
    .flatten()?;
    if built.2 {
        state::remember_valid_utf8(subject);
    }
    state::set_last_error(built.1);
    Some(built.0)
}

/// Whether dropping `v` can run no PHP code: scalars, and arrays of them
/// (the `$matches` of an earlier call, which nest up to three deep).
fn drops_quietly(v: Option<&Value>, depth: u8) -> bool {
    v.is_none_or(|v| value_drops_quietly(v, depth))
}

/// [`drops_quietly`] of a value: a shared array only loses a handle, so
/// its members are not looked at.
fn value_drops_quietly(v: &Value, depth: u8) -> bool {
    match v.kind() {
        Kind::Undef | Kind::Null | Kind::Bool(_) | Kind::Int(_) | Kind::Float(_) | Kind::Str(_) => {
            true
        }
        Kind::Array(a) => {
            a.refcount() > 1 || (depth < 3 && a.values().all(|x| value_drops_quietly(x, depth + 1)))
        }
        _ => false,
    }
}

/// The single match of [`do_match`]'s common `preg_match()`, read from the
/// PCRE2 ovector into the table of `$matches`.
fn in_place_first(re: &Regex, cfg: &MatchConfig, subject: &ZStr) -> Option<InPlace> {
    let num_subpats = re.capture_count() + 1;
    let utf = re.is_utf();
    let names = (re.name_count() != 0).then(|| re.group_names());
    let mut over = false;
    let fits = memory::match_fits_cheaply(re, subject.len());
    let found = php_pcre::match_first(re, cfg, subject.as_bytes(), true, |m| {
        if fits || memory::try_check(memory::match_size(&m, re, 0)) {
            Some(match names {
                Some(names) => named_subpats_table(m, names, utf),
                None => unnamed_subpats_table(m, num_subpats, 0, utf),
            })
        } else {
            over = true;
            None
        }
    })?;
    if over {
        return None;
    }
    let matches = match found.visited.flatten() {
        Some(m) => m,
        None if memory::try_check(0) => HashTable::new(),
        None => return None,
    };
    Some(InPlace {
        matches,
        result: match found.result {
            Ok(n) => Value::Int(i64::try_from(n).unwrap_or(i64::MAX)),
            Err(_) => Value::Bool(false),
        },
        last_error: Some(found.last_error),
        valid_utf8: found.subject_valid_utf8,
    })
}

/// Single `preg_match()` with non-zero `$flags` (`PREG_OFFSET_CAPTURE` /
/// `PREG_UNMATCHED_AS_NULL`) or non-zero `$offset`, without `Args` framing.
fn in_place_first_with(
    re: &Regex,
    cfg: &MatchConfig,
    subject: &ZStr,
    flags: i64,
    offset: i64,
) -> Option<InPlace> {
    const ALLOWED: i64 = php_pcre::PREG_OFFSET_CAPTURE | php_pcre::PREG_UNMATCHED_AS_NULL;
    if flags & !ALLOWED != 0 || offset == i64::MIN {
        return None;
    }
    let spans = php_pcre::match_one_spans(re, cfg, subject.as_bytes(), true, flags, offset);
    if spans.warning().is_some() {
        return None;
    }
    let res = match spans.result() {
        Ok(n) => Value::Int(i64::try_from(n).unwrap_or(i64::MAX)),
        Err(MatchFailure::Failed) => Value::Bool(false),
        Err(MatchFailure::InvalidFlags | MatchFailure::InvalidOffset) => return None,
    };
    if !memory::try_check(memory::spans_size(&spans, re, false, flags)) {
        return None;
    }
    let utf = re.is_utf();
    let num_subpats = re.capture_count() + 1;
    let matches = spans.matches().next().map_or_else(HashTable::new, |m| {
        if re.name_count() == 0 {
            unnamed_subpats_table(m, num_subpats, flags, utf)
        } else {
            named_subpats_table_with(m, re.group_names(), num_subpats, flags, utf)
        }
    });
    Some(InPlace {
        matches,
        result: res,
        last_error: spans.last_error(),
        valid_utf8: spans.subject_valid_utf8(),
    })
}

/// The `$matches` of a plain `preg_match_all()` (pattern order, no named
/// groups or marks), as [`do_match`]'s `match_all_plain` builds it.
fn in_place_all(re: &Regex, cfg: &MatchConfig, subject: &ZStr) -> Option<InPlace> {
    let bytes = subject.as_bytes();
    if !memory::match_all_fits(re, cfg, bytes) {
        return None;
    }
    if re.name_count() == 0 {
        if let Some(found) = in_place_all_flat(re, cfg, bytes) {
            return Some(found);
        }
    }
    let spans = php_pcre::match_all_spans(re, cfg, bytes, true, 0, 0);
    if spans.warning().is_some() || !spans.is_recorded() || spans.has_marks() {
        return None;
    }
    let result = match spans.result() {
        Ok(n) => Value::Int(i64::try_from(n).unwrap_or(i64::MAX)),
        Err(MatchFailure::Failed) => Value::Bool(false),
        Err(_) => return None,
    };
    if !memory::spans_fit_cheaply(&spans, re, bytes.len())
        && !memory::try_check(memory::spans_size(&spans, re, true, 0))
    {
        return None;
    }
    let num_subpats = re.capture_count() + 1;
    let matches = if re.name_count() == 0 {
        match_all_plain_table(&spans, bytes, num_subpats, 0, re.is_utf())
    } else {
        match_all_named_table(&spans, bytes, re.group_names(), num_subpats, re.is_utf())
    };
    Some(InPlace {
        matches,
        result,
        last_error: spans.last_error(),
        valid_utf8: spans.subject_valid_utf8(),
    })
}

thread_local! {
    /// The offsets [`in_place_all_flat`] collects, kept between calls so
    /// each one does not allocate its own.
    static FLAT: Cell<Vec<usize>> = const { Cell::new(Vec::new()) };
}

/// [`in_place_all`] without named groups, for a result that certainly
/// fits; `None` leaves the call to the general way.
fn in_place_all_flat(re: &Regex, cfg: &MatchConfig, subject: &[u8]) -> Option<InPlace> {
    let mut flat = FLAT.try_with(Cell::take).unwrap_or_default();
    flat.clear();
    let found = php_pcre::match_all_flat(re, cfg, subject, &mut flat)
        .filter(|&(n, _)| memory::matches_fit_cheaply(n, re, subject.len()))
        .map(|(n, error)| InPlace {
            matches: match_all_flat_table(&flat, n, subject, re.capture_count() + 1, re.is_utf()),
            result: if error == PregError::NoError {
                Value::Int(i64::try_from(n).unwrap_or(i64::MAX))
            } else {
                Value::Bool(false)
            },
            last_error: Some(error),
            valid_utf8: error == PregError::NoError && re.is_utf(),
        });
    // A runaway result is not kept around.
    if flat.capacity() <= 1 << 14 {
        let _ = FLAT.try_with(|c| c.set(flat));
    }
    found
}

/// Stores `table` as the new value of the variable: into the old array's
/// block when the variable is its only holder.
fn store_table(slot: &mut Value, table: HashTable) {
    if let KindMut::Array(mut old) = slot.kind_mut() {
        if old.refcount() == 1 && old.gc_root_mark() == 0 && !old.table().has_iterators() {
            drop(old.make_mut().replace_contents(table));
            return;
        }
    }
    slot.set(Value::Array(ZArray::from(table)));
}

thread_local! {
    /// The buffer `preg_replace()`'s result head is built in, kept between
    /// calls so each one does not allocate its own.
    static REPLACE_HEAD: Cell<Vec<u8>> = const { Cell::new(Vec::new()) };
}

/// `preg_replace($pattern, $replacement, $subject [, $limit])` of three
/// strings, for a pattern already compiled, without `Args` or a call frame:
/// the exactly sized result string. `None` (nothing done, no side effect)
/// when it would not be the same as the general path's: a pattern not
/// cached, a `memory_limit` that is near, an error PCRE2 reports (which the
/// general path turns into `NULL` and `preg_last_error()`).
pub(crate) fn replace_in_place(
    pattern: &ZStr,
    replacement: &ZStr,
    subject: &ZStr,
    limit: i64,
) -> Option<Value> {
    if state::config_stale() || !state::ctype_is_c() {
        return None;
    }
    let utf_known = state::known_valid_utf8(subject);
    let limit = limit_from_php(limit);
    let repl = Replacement::parse(replacement.as_bytes());
    if !memory::replace_fits(memory::literal_len(&repl), subject.len(), limit) {
        return None;
    }
    let head = REPLACE_HEAD.try_with(Cell::take).unwrap_or_default();
    let (value, head) = state::try_with_ref(|p| {
        let Some(re) = p.cached_ref(pattern.as_bytes(), pattern.hash_value()) else {
            return (None, head);
        };
        let cfg = p.config().with_known_valid_utf8(utf_known);
        let out = php_pcre::replace_split_with(re, &cfg, subject.as_bytes(), &repl, limit, head);
        match out.result {
            Err(_) => (None, Vec::new()),
            Ok(None) => (Some(Value::Str(subject.clone())), Vec::new()),
            Ok(Some((head, rest))) => {
                let len = head.len() + subject.len().saturating_sub(rest);
                if !memory::try_check(memory::string_size(len)) {
                    return (None, head);
                }
                let tail = subject.as_bytes().get(rest..).unwrap_or_default();
                (Some(Value::Str(ZStr::concat(&head, tail))), head)
            }
        }
    })
    .unwrap_or((None, Vec::new()));
    // A runaway buffer is not kept around.
    if head.capacity() <= 1 << 16 {
        let _ = REPLACE_HEAD.try_with(|c| c.set(head));
    }
    if value.is_some() {
        state::set_last_error(PregError::NoError);
    }
    value
}

/// `preg_split($pattern, $subject [, $limit [, $flags]])` for a pattern
/// already compiled, without `Args` or a call frame (see
/// [`replace_in_place`] for when this declines).
pub(crate) fn split_in_place(
    pattern: &ZStr,
    subject: &ZStr,
    limit: i64,
    flags: i64,
) -> Option<Value> {
    if state::config_stale() || !state::ctype_is_c() {
        return None;
    }
    let utf_known = state::known_valid_utf8(subject);
    let value = SPLIT_SPANS
        .try_with(|c| {
            let mut spans = c.take();
            spans.clear();
            let res = state::try_with_ref(|p| {
                let re = p.cached_ref(pattern.as_bytes(), pattern.hash_value())?;
                let no_empty = flags & php_pcre::PREG_SPLIT_NO_EMPTY != 0;
                if !memory::split_fits(re, subject.len(), no_empty) {
                    return None;
                }
                let cfg = p.config().with_known_valid_utf8(utf_known);
                let whole_tail =
                    php_pcre::split_spans(re, &cfg, subject.as_bytes(), limit, flags, &mut spans)
                        .ok()?;
                let offset_capture = flags & php_pcre::PREG_SPLIT_OFFSET_CAPTURE != 0;
                if (no_empty || offset_capture)
                    && !memory::try_check(memory::split_spans_size(&spans, offset_capture))
                {
                    return None;
                }
                Some(Value::Array(split_spans_to_zarray(
                    &spans,
                    subject,
                    re.is_utf(),
                    offset_capture,
                    whole_tail,
                )))
            })
            .flatten();
            if spans.capacity() <= 1 << 16 {
                c.set(spans);
            }
            res
        })
        .ok()
        .flatten();
    if value.is_some() {
        state::set_last_error(PregError::NoError);
    }
    value
}
// ---------------------------------------------------------------------------

fn preg_replace(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    replace_common(vm, a, false)
}

fn preg_filter(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    replace_common(vm, a, true)
}

/// `_preg_replace_common()`.
fn replace_common(vm: &mut Vm, a: &Args, is_filter: bool) -> VmResult<Value> {
    let regex = a.at(0);
    let replacement = a.at(1);
    let subject = a.at(2);
    let limit = limit_from_php(a.int(3));
    if matches!(replacement.kind(), Kind::Array(_)) && !matches!(regex.kind(), Kind::Array(_)) {
        return Err(a.type_error(
            vm,
            1,
            "must be of type array when argument #2 ($replacement) is an array, string given",
        ));
    }
    let mut count = 0usize;
    let result = if let Kind::Array(subjects) = subject.kind() {
        let mut out = HashTable::with_capacity(subjects.len());
        let mut pending = Pending::default();
        for (key, entry) in entries(subjects) {
            let old = count;
            let Some(s) = pending.absorb(vm.value_to_string(&entry))? else {
                continue;
            };
            if pending.is_set() {
                continue;
            }
            let r = replace_in_subject(vm, &regex, &replacement, &s, limit, &mut count);
            if let Some(Some(r)) = pending.absorb(r)? {
                if !is_filter || count > old {
                    out.insert(key, Value::Str(result_str(r, &s)));
                }
            }
        }
        pending.finish(Value::Array(ZArray::from(out)))?
    } else {
        let s = vm.value_to_string(&subject)?;
        match replace_in_subject(vm, &regex, &replacement, &s, limit, &mut count)? {
            Some(r) if !is_filter || count > 0 => Value::Str(result_str(r, &s)),
            _ => Value::Null,
        }
    };
    if a.has(4) {
        a.set_ref(4, Value::Int(count_value(count)));
    }
    Ok(result)
}

/// An exception raised while looping over an array subject.
///
/// PHP keeps iterating with the exception pending: later elements are
/// still converted to strings (emitting their conversion warnings) but no
/// more matching or callback calls happen. Other unwinds (`exit`, fatal
/// errors) propagate immediately.
#[derive(Default)]
struct Pending(Option<Throw>);

impl Pending {
    /// Records an exception from `r`; `Ok(None)` when `r` threw one.
    fn absorb<T>(&mut self, r: VmResult<T>) -> VmResult<Option<T>> {
        match r {
            Ok(v) => Ok(Some(v)),
            Err(Throw::Exception(e)) => {
                if self.0.is_none() {
                    self.0 = Some(Throw::Exception(e));
                }
                Ok(None)
            }
            Err(t) => Err(t),
        }
    }

    /// Whether an exception is pending.
    fn is_set(&self) -> bool {
        self.0.is_some()
    }

    /// Rethrows the pending exception, or returns `v`.
    fn finish<T>(self, v: T) -> VmResult<T> {
        match self.0 {
            Some(t) => Err(t),
            None => Ok(v),
        }
    }
}

/// The `(key, value)` pairs of an array, copied out so the VM can be
/// re-entered while iterating.
fn entries(arr: &ZArray) -> Vec<(ArrayKey, Value)> {
    arr.iter().map(|(k, v)| (k.clone(), v.deref())).collect()
}

fn count_value(count: usize) -> i64 {
    i64::try_from(count).unwrap_or(i64::MAX)
}

/// What a subject became.
enum Replaced {
    /// No replacement was made: php-src returns the subject string itself
    /// (`zend_string_copy`, which `debug_zval_dump()` shows in its
    /// refcount).
    Subject,
    /// The new string.
    New(ZStr),
}

impl Replaced {
    /// The bytes of the result for `subject`.
    fn bytes<'a>(&'a self, subject: &'a [u8]) -> &'a [u8] {
        match self {
            Self::Subject => subject,
            Self::New(v) => v.as_bytes(),
        }
    }
}

/// The PHP string of a [`Replaced`] of `subject`.
fn result_str(r: Replaced, subject: &ZStr) -> ZStr {
    match r {
        Replaced::Subject => subject.clone(),
        Replaced::New(v) => v,
    }
}

/// `php_replace_in_subject()`: `Ok(None)` is PHP's `NULL` result.
fn replace_in_subject(
    vm: &mut Vm,
    regex: &Value,
    replacement: &Value,
    subject_str: &ZStr,
    limit: usize,
    count: &mut usize,
) -> VmResult<Option<Replaced>> {
    let subject = subject_str.as_bytes();
    let Kind::Array(patterns) = regex.kind() else {
        let pattern = vm.value_to_string(regex)?;
        let rep = vm.value_to_string(replacement)?;
        return replace_one(
            vm,
            &pattern,
            rep.as_bytes(),
            subject,
            state::known_valid_utf8(subject_str),
            limit,
            count,
        );
    };
    // php_pcre_replace_array()
    let replacements = match replacement.kind() {
        Kind::Array(r) => Some(entries(r)),
        _ => None,
    };
    let single = match replacement.kind() {
        Kind::Array(_) => None,
        _ => Some(vm.value_to_string(replacement)?),
    };
    let mut next_replacement = replacements.map(Vec::into_iter);
    // `php_pcre_replace_array()` passes each result on as the next
    // subject: the subject string itself as long as nothing was replaced.
    let mut current = Replaced::Subject;
    for (_, entry) in entries(patterns) {
        let pattern = vm.value_to_string(&entry)?;
        let rep = match (&mut next_replacement, &single) {
            (Some(it), _) => match it.next() {
                Some((_, v)) => vm.value_to_string(&v)?,
                None => ZStr::from(""),
            },
            (None, Some(s)) => s.clone(),
            (None, None) => ZStr::from(""),
        };
        let bytes = current.bytes(subject);
        match replace_one(vm, &pattern, rep.as_bytes(), bytes, false, limit, count)? {
            Some(Replaced::New(r)) => current = Replaced::New(r),
            Some(Replaced::Subject) => {}
            None => return Ok(None),
        }
    }
    Ok(Some(current))
}

/// `php_pcre_replace()` for one pattern and one replacement string.
fn replace_one(
    vm: &mut Vm,
    pattern: &ZStr,
    replacement: &[u8],
    subject: &[u8],
    valid_utf8: bool,
    limit: usize,
    count: &mut usize,
) -> VmResult<Option<Replaced>> {
    let Some(re) = state::compile(vm, pattern)? else {
        return Ok(None);
    };
    let cfg = config().with_known_valid_utf8(valid_utf8);
    let replacement = Replacement::parse(replacement);
    memory::precheck_replace(vm, &re, &cfg, subject, &replacement, limit)?;
    let out = php_pcre::replace_split(&re, &cfg, subject, &replacement, limit);
    *count += out.count;
    state::set_last_error(out.last_error());
    replaced(vm, out, subject)
}

/// The [`Replaced`] of a replacement call of `subject` (`None`: PHP's
/// `NULL`): with no replacement, the subject itself (`result == NULL` →
/// `zend_string_copy(subject_str)`), which needs no memory; otherwise the
/// new string, checked against the memory limit and then made in one
/// allocation of its exact size from the bytes built so far and the
/// subject's tail (`not_matched:`'s `zend_string_realloc(result,
/// alloc_len)` + `memcpy`). The result was built in a buffer with spare
/// room, then cut to size (a `realloc`) and copied into a new string block:
/// two allocator calls and a copy more than this.
fn replaced(
    vm: &mut Vm,
    out: php_pcre::ReplaceSplit,
    subject: &[u8],
) -> VmResult<Option<Replaced>> {
    let len = out.result_len(subject);
    match out.result {
        Err(_) => Ok(None),
        Ok(None) => Ok(Some(Replaced::Subject)),
        Ok(Some((head, rest))) => {
            memory::check(vm, memory::string_size(len.unwrap_or(0)))?;
            let tail = subject.get(rest..).unwrap_or_default();
            Ok(Some(Replaced::New(ZStr::concat(&head, tail))))
        }
    }
}

// ---------------------------------------------------------------------------
// preg_replace_callback / preg_replace_callback_array
// ---------------------------------------------------------------------------

fn preg_replace_callback(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let regex = a.at(0);
    let callback = resolve_callback(vm, a, &a.at(1))?;
    let subject = a.at(2);
    let limit = limit_from_php(a.int(3));
    let flags = a.int(5);
    let mut count = 0usize;
    let result = replace_func_impl(vm, &regex, &callback, &subject, limit, flags, &mut count)?;
    if a.has(4) {
        a.set_ref(4, Value::Int(count_value(count)));
    }
    Ok(result)
}

fn preg_replace_callback_array(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let patterns = a.array(0);
    let mut subject = a.at(1);
    let limit = limit_from_php(a.int(2));
    let flags = a.int(4);
    let mut count = 0usize;
    for (key, callback) in entries(&patterns) {
        let KeyOwned::Str(pattern) = key.into_owned() else {
            return Err(a.type_error(vm, 1, "must contain only string patterns as keys"));
        };
        // `zend_is_callable(replace, &fcc, NULL)`: each entry is resolved
        // (and deprecated) once, before its pattern runs.
        let call = match vm.resolve_callable(&callback)? {
            Ok(call) => dynamic(call),
            Err(_) => return Err(a.type_error(vm, 1, "must contain only valid callbacks")),
        };
        let result = replace_func_impl(
            vm,
            &Value::Str(pattern),
            &call,
            &subject,
            limit,
            flags,
            &mut count,
        )?;
        if result.is_null() {
            return Ok(Value::Null);
        }
        subject = result;
    }
    if a.has(3) {
        a.set_ref(3, Value::Int(count_value(count)));
    }
    Ok(subject)
}

/// `Z_PARAM_FUNC` for `preg_replace_callback()`'s `$callback`: resolved
/// once, in the calling user frame's scope, raising the callable
/// deprecations there (`zend_fcall_info_init`); every match calls that
/// resolution (`zend_call_known_fcc`). The `callable` parameter type
/// already rejected what does not resolve, unless resolving it again
/// failed.
fn resolve_callback(vm: &mut Vm, a: &Args, callback: &Value) -> VmResult<PendingCall> {
    // What the `callable` check found, when nothing can differ.
    if let Some(call) = vm.take_checked_callable(callback) {
        return Ok(dynamic(call));
    }
    if let Some(call) = vm.closure_value_call(callback) {
        return Ok(dynamic(call));
    }
    match vm.resolve_callable(callback)? {
        Ok(call) => Ok(dynamic(call)),
        Err(reason) => Err(a.type_error(vm, 2, &format!("must be a valid callback, {reason}"))),
    }
}

/// `zend_call_function()` marks the call `ZEND_CALL_DYNAMIC` (`compact()`,
/// `func_get_args()` & co. refuse it).
fn dynamic(mut call: PendingCall) -> PendingCall {
    call.dynamic = true;
    call
}

/// `php_preg_replace_func_impl()`.
fn replace_func_impl(
    vm: &mut Vm,
    regex: &Value,
    callback: &PendingCall,
    subject: &Value,
    limit: usize,
    flags: i64,
    count: &mut usize,
) -> VmResult<Value> {
    if let Kind::Array(subjects) = subject.kind() {
        let mut out = HashTable::with_capacity(subjects.len());
        let mut pending = Pending::default();
        for (key, entry) in entries(subjects) {
            let Some(s) = pending.absorb(vm.value_to_string(&entry))? else {
                continue;
            };
            if pending.is_set() {
                continue;
            }
            let r = replace_func_in_subject(vm, regex, callback, &s, limit, flags, count);
            if let Some(Some(r)) = pending.absorb(r)? {
                out.insert(key, Value::Str(result_str(r, &s)));
            }
        }
        return pending.finish(Value::Array(ZArray::from(out)));
    }
    let s = vm.value_to_string(subject)?;
    Ok(
        match replace_func_in_subject(vm, regex, callback, &s, limit, flags, count)? {
            Some(r) => Value::Str(result_str(r, &s)),
            None => Value::Null,
        },
    )
}

/// `php_replace_in_subject_func()`.
fn replace_func_in_subject(
    vm: &mut Vm,
    regex: &Value,
    callback: &PendingCall,
    subject_str: &ZStr,
    limit: usize,
    flags: i64,
    count: &mut usize,
) -> VmResult<Option<Replaced>> {
    let subject = subject_str.as_bytes();
    let Kind::Array(patterns) = regex.kind() else {
        let pattern = vm.value_to_string(regex)?;
        return replace_func(
            vm,
            &pattern,
            callback,
            subject,
            state::known_valid_utf8(subject_str),
            limit,
            flags,
            count,
        );
    };
    let mut current = Replaced::Subject;
    for (_, entry) in entries(patterns) {
        let pattern = vm.value_to_string(&entry)?;
        let bytes = current.bytes(subject);
        match replace_func(vm, &pattern, callback, bytes, false, limit, flags, count)? {
            Some(Replaced::New(r)) => current = Replaced::New(r),
            Some(Replaced::Subject) => {}
            None => return Ok(None),
        }
    }
    Ok(Some(current))
}

/// `php_pcre_replace_func()`: one pattern, one subject.
#[allow(clippy::too_many_arguments)]
fn replace_func(
    vm: &mut Vm,
    pattern: &ZStr,
    callback: &PendingCall,
    subject: &[u8],
    valid_utf8: bool,
    limit: usize,
    flags: i64,
    count: &mut usize,
) -> VmResult<Option<Replaced>> {
    let Some(re) = state::compile(vm, pattern)? else {
        return Ok(None);
    };
    let cfg = config().with_known_valid_utf8(valid_utf8);
    state::set_last_error(PregError::NoError);
    let mut thrown = None;
    let out = if re.name_count() == 0 {
        // No named groups: the capture list is built straight from the
        // match, with no intermediate `MatchArray`.
        let num_subpats = re.capture_count() + 1;
        php_pcre::replace_callback_ref_split(&re, &cfg, subject, limit, |m, out| {
            if thrown.is_some() {
                return false;
            }
            let arr = unnamed_subpats(m, num_subpats, flags, false);
            match call_replacement_into(vm, callback, arr, out) {
                Ok(()) => true,
                Err(t) => {
                    thrown = Some(t);
                    false
                }
            }
        })
    } else {
        php_pcre::replace_callback_split(&re, &cfg, subject, limit, flags, |m| {
            if thrown.is_some() {
                return None;
            }
            match call_replacement(vm, callback, m) {
                Ok(s) => Some(s),
                Err(t) => {
                    thrown = Some(t);
                    None
                }
            }
        })
    };
    *count += out.count;
    state::set_last_error(out.last_error());
    if let Some(t) = thrown {
        return Err(t);
    }
    replaced(vm, out, subject)
}

/// `preg_do_repl_func()`: calls the resolved user callback with the match
/// array and converts its return value to a string.
fn call_replacement(
    vm: &mut Vm,
    callback: &PendingCall,
    m: php_pcre::MatchArray,
) -> VmResult<Vec<u8>> {
    // The resolved callable as a prepared call (`zend_fcall_info_cache`):
    // no copy of the template and no argument vector per match.
    let ret = vm.call_prepared(callback, &mut [Value::Array(to_zarray(m, false))])?;
    match ret.deref().into_owned() {
        Owned::Str(s) => Ok(s.as_bytes().to_vec()),
        other => Ok(vm.value_to_string(&Value::from(other))?.as_bytes().to_vec()),
    }
}

/// [`call_replacement`] for a capture list already built: appends the
/// callback's return value, as a string, to `out`.
fn call_replacement_into(
    vm: &mut Vm,
    callback: &PendingCall,
    arr: ZArray,
    out: &mut Vec<u8>,
) -> VmResult<()> {
    let ret = vm.call_prepared(callback, &mut [Value::Array(arr)])?;
    match ret.deref().into_owned() {
        Owned::Str(s) => out.extend_from_slice(s.as_bytes()),
        other => out.extend_from_slice(vm.value_to_string(&Value::from(other))?.as_bytes()),
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// preg_split / preg_grep / preg_quote / preg_last_error
// ---------------------------------------------------------------------------

thread_local! {
    /// The span list `preg_split()` fills, kept between calls so each one
    /// does not allocate its own.
    static SPLIT_SPANS: Cell<Vec<(usize, usize)>> = const { Cell::new(Vec::new()) };
}

fn preg_split(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let mut spans = SPLIT_SPANS.try_with(Cell::take).unwrap_or_default();
    spans.clear();
    let result = split_into(vm, a, &mut spans);
    // A runaway result is not kept around.
    if spans.capacity() <= 1 << 16 {
        let _ = SPLIT_SPANS.try_with(|c| c.set(spans));
    }
    result
}

fn split_into(vm: &mut Vm, a: &mut Args, spans: &mut Vec<(usize, usize)>) -> VmResult<Value> {
    let pattern = a.str(0);
    let subject = a.str(1);
    let limit = a.int(2);
    let flags = a.int(3);
    let Some((re, cfg)) = state::compile_and_config(vm, &pattern, &subject)? else {
        return Ok(Value::Bool(false));
    };
    let no_empty = flags & php_pcre::PREG_SPLIT_NO_EMPTY != 0;
    memory::precheck_split(vm, &re, &cfg, subject.as_bytes(), no_empty)?;
    match php_pcre::split_spans(&re, &cfg, subject.as_bytes(), limit, flags, spans) {
        Ok(whole_tail) => {
            state::set_last_error(PregError::NoError);
            let offset_capture = flags & php_pcre::PREG_SPLIT_OFFSET_CAPTURE != 0;
            memory::check(vm, memory::split_spans_size(spans, offset_capture))?;
            Ok(Value::Array(split_spans_to_zarray(
                spans,
                &subject,
                re.is_utf(),
                offset_capture,
                whole_tail,
            )))
        }
        Err(e) => {
            state::set_last_error(e);
            Ok(Value::Bool(false))
        }
    }
}

fn preg_grep(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let pattern = a.str(0);
    let input = a.array(1);
    let invert = a.int(2) & php_pcre::PREG_GREP_INVERT != 0;
    let Some(re) = state::compile(vm, &pattern)? else {
        return Ok(Value::Bool(false));
    };
    grep_impl(vm, &re, &input, invert)
}

/// `preg_grep($pattern, $array [, $flags])` of an array of strings for a
/// pattern already compiled, without `Args` or a call frame (see
/// [`replace_in_place`] for when this declines; it also declines for an
/// entry that is not a string, and for a PCRE2 error).
pub(crate) fn grep_in_place(pattern: &ZStr, input: &ZArray, flags: i64) -> Option<Value> {
    if state::config_stale() || !state::ctype_is_c() {
        return None;
    }
    let invert = flags & php_pcre::PREG_GREP_INVERT != 0;
    let value = state::try_with_ref(|p| {
        let re = p.cached_ref(pattern.as_bytes(), pattern.hash_value())?;
        let cfg = p.config();
        let mut out = HashTable::new();
        for (key, entry) in input {
            let Kind::Str(s) = entry.kind() else {
                return None;
            };
            if php_pcre::grep_one(re, &cfg, s.as_bytes(), invert).ok()? {
                out.insert(key.clone(), entry.clone());
            }
        }
        Some(Value::Array(ZArray::from(out)))
    })
    .flatten();
    if value.is_some() {
        state::set_last_error(PregError::NoError);
    }
    value
}

/// `php_pcre_grep_impl()`.
fn grep_impl(vm: &mut Vm, re: &Regex, input: &ZArray, invert: bool) -> VmResult<Value> {
    let cfg = config();
    state::set_last_error(PregError::NoError);
    let mut out = HashTable::new();
    let mut pending = Pending::default();
    // Entries are copied as they are, so references stay references.
    for (key, entry) in input {
        let kept = if let Kind::Str(s) = entry.kind() {
            if pending.is_set() {
                continue;
            }
            php_pcre::grep_one(re, &cfg, s.as_bytes(), invert)
        } else {
            let Some(s) = pending.absorb(vm.value_to_string(&entry.deref()))? else {
                continue;
            };
            if pending.is_set() {
                continue;
            }
            php_pcre::grep_one(re, &cfg, s.as_bytes(), invert)
        };
        match kept {
            Ok(true) => {
                out.insert(key.clone(), entry.clone());
            }
            Ok(false) => {}
            Err(e) => {
                state::set_last_error(e);
                return Ok(Value::Bool(false));
            }
        }
    }
    pending.finish(Value::Array(ZArray::from(out)))
}

#[allow(clippy::unnecessary_wraps)] // the `NativeFn` signature
fn preg_quote(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let Some(s_ref) = a.values.first().and_then(Value::as_str) else {
        let s = a.str(0);
        if s.is_empty() {
            return Ok(Value::Str(ZStr::empty()));
        }
        let delim = a.values.get(1).and_then(Value::as_str).map(ZStr::as_bytes);
        return Ok(Value::Str(
            match php_pcre::quoted_len(s.as_bytes(), delim) {
                Some(len) => ZStr::build(len, |out| php_pcre::quote_into(s.as_bytes(), delim, out)),
                None => s,
            },
        ));
    };
    let bytes = s_ref.as_bytes();
    if bytes.is_empty() {
        return Ok(Value::Str(ZStr::empty()));
    }
    let delim = a.values.get(1).and_then(Value::as_str).map(ZStr::as_bytes);
    if bytes.len() <= 128 {
        let mut buf = [0u8; 512];
        if let Ok(res) = php_pcre::quote_single_pass(bytes, delim, &mut buf) {
            return Ok(Value::Str(match res {
                Some(len) => ZStr::new(&buf[..len]),
                None => s_ref.clone(),
            }));
        }
    }
    Ok(Value::Str(match php_pcre::quoted_len(bytes, delim) {
        Some(len) => ZStr::build(len, |out| php_pcre::quote_into(bytes, delim, out)),
        None => s_ref.clone(),
    }))
}

#[allow(clippy::unnecessary_wraps)] // the `NativeFn` signature
fn preg_last_error(_vm: &mut Vm, _a: &mut Args) -> VmResult<Value> {
    Ok(Value::Int(state::last_error().code()))
}

#[allow(clippy::unnecessary_wraps)] // the `NativeFn` signature
fn preg_last_error_msg(_vm: &mut Vm, _a: &mut Args) -> VmResult<Value> {
    Ok(Value::from(state::last_error().message()))
}
