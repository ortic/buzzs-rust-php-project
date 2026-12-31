// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Direct leaf builtins: `mb_*` functions (ref: `ext/mbstring/mbstring.c`).
//!
//! The default encoding is the extension's request state, which lives in
//! `php-mbstring` (thread-local) so that it can be read from here. Each
//! function runs the same `MbState` method as the extension's handler, and
//! answers only what that reports nothing and throws nothing about: an
//! error, a diagnostic or an encoding it would warn about is the handler's.

use super::strings::steal_unique_str;
use super::{str_value, Entry, MutEntry};
use crate::vm::Vm;
use php_mbstring::encoding::EncodingNo;
use php_mbstring::state::EncodingList;
use php_mbstring::strings::{self, StrposError, StrstrVariant};
use php_mbstring::{Encoding, MbResult, MbState};
use php_runtime::Kind;
use php_runtime::{Value, ZArray, ZStr};
use std::borrow::Cow;

/// The input size above which the handlers reserve `memory_limit`: left to them.
const LARGE: usize = 64 * 1024;

/// Runs `f` on the request state; `None` if it fails or reports (the state
/// is then as it was, so the handler repeats the call and reports it).
fn state<R>(enc: Option<&[u8]>, f: impl FnOnce(&mut MbState) -> MbResult<R>) -> Option<R> {
    php_mbstring::state::try_with_request(|st| {
        if enc.is_some_and(|name| !st.encoding_resolves_quietly(name)) {
            return None;
        }
        let (diagnostics, illegal) = (st.diagnostics.len(), st.illegalchars);
        match f(st) {
            Ok(r) if st.diagnostics.len() == diagnostics => Some(r),
            _ => {
                st.diagnostics.truncate(diagnostics);
                st.illegalchars = illegal;
                None
            }
        }
    })
    .flatten()
}

/// Whether `enc` (`None`: the internal encoding) resolves cleanly to UTF-8
/// without touching `REQUEST`'s `RefCell`.
///
/// Observability guard: if `enc` is `Some(...)` and `REQUEST.last_used_encoding`
/// currently holds a deprecated encoding (`Base64`, `QPrint`, `HTML-ENTITIES`,
/// `Uuencode`), we fall through so `get_encoding` updates `last_used_encoding`
/// identically to php-src's `php_mb_get_encoding`.
#[inline]
fn is_utf8(enc: Option<&[u8]>) -> bool {
    php_mbstring::state::is_utf8_name_fast(enc)
        && (enc.is_none() || !php_mbstring::state::last_used_is_deprecated())
}

/// The string argument `i`.
fn str_at<'a>(args: &[&'a Value], i: usize) -> Option<&'a ZStr> {
    match args.get(i).map(|v| v.kind()) {
        Some(Kind::Str(s)) => Some(s),
        _ => None,
    }
}

/// The int argument `i`, `default` if omitted.
fn int_or(args: &[&Value], i: usize, default: i64) -> Option<i64> {
    match args.get(i).map(|v| v.kind()) {
        None => Some(default),
        Some(Kind::Int(n)) => Some(*n),
        _ => None,
    }
}

/// The `?int` argument `i`.
fn opt_int(args: &[&Value], i: usize) -> Option<Option<i64>> {
    match args.get(i).map(|v| v.kind()) {
        None | Some(Kind::Null) => Some(None),
        Some(Kind::Int(n)) => Some(Some(*n)),
        _ => None,
    }
}

/// The `?string` argument `i`.
fn opt_str<'a>(args: &[&'a Value], i: usize) -> Option<Option<&'a [u8]>> {
    match args.get(i).map(|v| v.kind()) {
        None | Some(Kind::Null) => Some(None),
        Some(Kind::Str(s)) => Some(Some(s.as_bytes())),
        _ => None,
    }
}

/// The `?string` argument `i` from owned mutable-slot arguments.
fn opt_str_val(args: &[Value], i: usize) -> Option<Option<&[u8]>> {
    match args.get(i).map(Value::kind) {
        None | Some(Kind::Null) => Some(None),
        Some(Kind::Str(s)) => Some(Some(s.as_bytes())),
        _ => None,
    }
}

fn int_or_false(n: Option<i64>) -> Value {
    n.map_or(Value::Bool(false), Value::Int)
}

fn str_or_false(s: Option<Vec<u8>>) -> Value {
    s.map_or(Value::Bool(false), str_value)
}

fn to_i64(n: usize) -> Option<i64> {
    i64::try_from(n).ok()
}

/// `mb_strlen($string, $encoding = null)`.
///
/// Observability invariants (UTF-8 lock-free fast path):
/// - Guarded by `is_utf8(enc)` (lock-free `INTERNAL_IS_UTF8`).
/// - Valid UTF-8 and ASCII strings cache `F_VALID_UTF8` (matching php-src's
///   `mb_get_strlen` -> `mb_check_str_encoding`) and count non-continuation
///   bytes via SSE2/SWAR `fast_strlen_utf8` without touching `REQUEST`.
fn mb_strlen(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    if args.len() > 2 {
        return None;
    }
    let s = str_at(args, 0)?;
    let enc = opt_str(args, 1)?;
    if is_utf8(enc) {
        if s.is_valid_utf8() {
            return Some(Value::Int(to_i64(strings::fast_strlen_utf8(s.as_bytes()))?));
        }
        if s.as_bytes().is_ascii() {
            s.mark_valid_utf8();
            return Some(Value::Int(to_i64(s.len())?));
        }
        if s.check_valid_utf8() {
            return Some(Value::Int(to_i64(strings::fast_strlen_utf8(s.as_bytes()))?));
        }
    }
    state(enc, |st| st.mb_strlen(s.as_bytes(), enc)).map(Value::Int)
}

/// The `take` characters of `s` from the character `from` on, when `s` is
/// valid UTF-8 up to the last of them: what follows is not looked at, as it
/// changes nothing (`mb_get_substr_slow()` stops there too).
fn utf8_part(s: &[u8], from: usize, take: usize) -> Option<&[u8]> {
    let ends = from.saturating_add(take);
    if let Some(head) = s.get(..ends) {
        if head.is_ascii() {
            return Some(&head[from..]);
        }
    }
    let start = utf8_offset(s, from);
    let end = start + utf8_offset(&s[start..], take);
    std::str::from_utf8(&s[..end]).ok()?;
    Some(&s[start..end])
}

/// Where the character `n` of `s` starts (its length if it has no more), by
/// the bytes that are not continuations.
fn utf8_offset(s: &[u8], mut n: usize) -> usize {
    let starts = |b: &u8| b.cast_signed() >= -0x40;
    let mut at = 0;
    for block in s.as_chunks::<32>().0 {
        let here = block.iter().map(|b| u8::from(starts(b))).sum::<u8>();
        if usize::from(here) > n {
            break;
        }
        n -= usize::from(here);
        at += 32;
    }
    for b in &s[at..] {
        if starts(b) {
            if n == 0 {
                return at;
            }
            n -= 1;
        }
        at += 1;
    }
    at
}

/// `mb_substr($string, $start, $length = null, $encoding = null)`.
fn mb_substr(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    if args.len() > 4 || args.len() < 2 {
        return None;
    }
    let s = str_at(args, 0)?;
    let start = int_or(args, 1, 0)?;
    let len = opt_int(args, 2)?;
    let enc = opt_str(args, 3)?;
    if let (Ok(from), Some(Ok(take)), true) = (
        usize::try_from(start),
        len.map(usize::try_from),
        is_utf8(enc),
    ) {
        if let Some(part) = utf8_part(s.as_bytes(), from, take) {
            if part.len() > LARGE && !super::strings::fits(super::strings::zstr_size(part.len())) {
                return None;
            }
            return Some(Value::Str(ZStr::init_fast(part)));
        }
    }
    if s.len() > LARGE || start == i64::MIN || len == Some(i64::MIN) {
        return None;
    }
    // ASCII text in UTF-8: a character is a byte (the offsets are those of
    // `PHP_FUNCTION(mb_substr)` over `mblen` = the byte length).
    if s.is_ascii() && is_utf8(enc) {
        let n = to_i64(s.len())?;
        let from = if start < 0 {
            (n + start).max(0)
        } else {
            start.min(n)
        };
        let take = match len {
            None => n - from,
            Some(l) if l < 0 => ((n - from) + l).max(0),
            Some(l) => l.min(n - from),
        };
        let (from, end) = (
            usize::try_from(from).ok()?,
            usize::try_from(from + take).ok()?,
        );
        // `mb_get_substr`: a new string even of the whole input.
        return Some(Value::Str(ZStr::init_fast(&s.as_bytes()[from..end])));
    }
    state(enc, |st| st.mb_substr(s.as_bytes(), start, len, enc)).map(str_value)
}

/// The arguments of `mb_strpos` and the like.
fn pos_args<'a>(args: &[&'a Value]) -> Option<(&'a ZStr, &'a ZStr, i64, Option<&'a [u8]>)> {
    if args.len() > 4 || args.len() < 2 {
        return None;
    }
    let (h, n) = (str_at(args, 0)?, str_at(args, 1)?);
    Some((h, n, int_or(args, 2, 0)?, opt_str(args, 3)?))
}

/// `mb_strpos($haystack, $needle, $offset = 0, $encoding = null)`.
fn mb_strpos(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let (h, n, off, enc) = pos_args(args)?;
    if is_utf8(enc) {
        return match strings::find_strpos_utf8(h.as_bytes(), n.as_bytes(), off, false) {
            Ok(p) => Some(Value::Int(to_i64(p)?)),
            Err(StrposError::NotFound) => Some(Value::Bool(false)),
            Err(StrposError::Offset) => None,
        };
    }
    state(enc, |st| st.mb_strpos(h.as_bytes(), n.as_bytes(), off, enc)).map(int_or_false)
}

/// `mb_strrpos($haystack, $needle, $offset = 0, $encoding = null)`.
fn mb_strrpos(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let (h, n, off, enc) = pos_args(args)?;
    if is_utf8(enc) {
        return match strings::find_strpos_utf8(h.as_bytes(), n.as_bytes(), off, true) {
            Ok(p) => Some(Value::Int(to_i64(p)?)),
            Err(StrposError::NotFound) => Some(Value::Bool(false)),
            Err(StrposError::Offset) => None,
        };
    }
    state(enc, |st| {
        st.mb_strrpos(h.as_bytes(), n.as_bytes(), off, enc)
    })
    .map(int_or_false)
}

/// `mb_stripos($haystack, $needle, $offset = 0, $encoding = null)`.
///
/// Observability invariants (UTF-8 ASCII fast path):
/// - Guarded by `is_utf8(enc)` (lock-free `INTERNAL_IS_UTF8`) and both
///   `$haystack` and `$needle` being pure ASCII (under UTF-8 `FoldSimple`,
///   ASCII bytes map 1:1 via ASCII lowercase with zero allocations).
/// - Out-of-range `$offset` returns `None` so the handler throws `ValueError`.
fn mb_stripos(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let (h, n, off, enc) = pos_args(args)?;
    if is_utf8(enc) && h.as_bytes().is_ascii() && n.as_bytes().is_ascii() {
        return match strings::find_stripos_ascii(h.as_bytes(), n.as_bytes(), off, false) {
            Ok(p) => Some(Value::Int(to_i64(p)?)),
            Err(StrposError::NotFound) => Some(Value::Bool(false)),
            Err(StrposError::Offset) => None,
        };
    }
    if h.len() > LARGE || n.len() > LARGE {
        return None;
    }
    state(enc, |st| {
        st.mb_stripos(h.as_bytes(), n.as_bytes(), off, enc)
    })
    .map(int_or_false)
}

/// `mb_strripos($haystack, $needle, $offset = 0, $encoding = null)`.
///
/// Observability invariants: same as [`mb_stripos`].
fn mb_strripos(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let (h, n, off, enc) = pos_args(args)?;
    if is_utf8(enc) && h.as_bytes().is_ascii() && n.as_bytes().is_ascii() {
        return match strings::find_stripos_ascii(h.as_bytes(), n.as_bytes(), off, true) {
            Ok(p) => Some(Value::Int(to_i64(p)?)),
            Err(StrposError::NotFound) => Some(Value::Bool(false)),
            Err(StrposError::Offset) => None,
        };
    }
    if h.len() > LARGE || n.len() > LARGE {
        return None;
    }
    state(enc, |st| {
        st.mb_strripos(h.as_bytes(), n.as_bytes(), off, enc)
    })
    .map(int_or_false)
}

/// `mb_strstr($haystack, $needle, $before_needle = false, $encoding = null)`
/// and its variants.
fn strstr(args: &[&Value], variant: StrstrVariant) -> Option<Value> {
    if args.len() > 4 || args.len() < 2 {
        return None;
    }
    let (h, n) = (str_at(args, 0)?, str_at(args, 1)?);
    if h.len() > LARGE || n.len() > LARGE {
        return None;
    }
    let before = match args.get(2).map(|v| v.kind()) {
        None => false,
        Some(Kind::Bool(b)) => *b,
        _ => return None,
    };
    let enc = opt_str(args, 3)?;
    // A non-empty needle in valid UTF-8 text is found at a character
    // boundary by a byte search (UTF-8 is self-synchronizing).
    if matches!(variant, StrstrVariant::Strstr | StrstrVariant::Strrchr)
        && !n.is_empty()
        && (h.is_ascii() || h.is_valid_utf8())
        && (n.is_ascii() || n.is_valid_utf8())
        && is_utf8(enc)
    {
        let (hb, nb) = (h.as_bytes(), n.as_bytes());
        let at = if matches!(variant, StrstrVariant::Strstr) {
            php_stdstr::search::memnstr(hb, nb)
        } else {
            php_stdstr::search::memnrstr(hb, nb)
        };
        return Some(match at {
            None => Value::Bool(false),
            Some(p) => {
                // `mb_get_substr`: a new string even of the whole haystack.
                let piece = if before { &hb[..p] } else { &hb[p..] };
                Value::Str(ZStr::init_fast(piece))
            }
        });
    }
    state(enc, |st| {
        st.mb_strstr_variant(variant, h.as_bytes(), n.as_bytes(), before, enc)
    })
    .map(str_or_false)
}

fn mb_strstr(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    strstr(args, StrstrVariant::Strstr)
}

fn mb_strrchr(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    strstr(args, StrstrVariant::Strrchr)
}

fn mb_stristr(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    strstr(args, StrstrVariant::Stristr)
}

fn mb_strrichr(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    strstr(args, StrstrVariant::Strrichr)
}

/// `mb_substr_count($haystack, $needle, $encoding = null)`.
///
/// Observability invariants (UTF-8 lock-free fast path):
/// - Empty `$needle` returns `None` so the handler throws `ValueError`.
/// - Guarded by `is_utf8(enc)` (lock-free `INTERNAL_IS_UTF8`).
/// - Both `$haystack` and `$needle` must be valid UTF-8 (`check_valid_utf8`,
///   caching `F_VALID_UTF8` identically to php-src `mbstring.c:2358-2370`);
///   invalid UTF-8 bails to `fast_convert(..., ErrorMode::BadUtf8)`.
fn mb_substr_count(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    if args.len() > 3 || args.len() < 2 {
        return None;
    }
    let (h, n) = (str_at(args, 0)?, str_at(args, 1)?);
    let enc = opt_str(args, 2)?;
    if !n.is_empty() && is_utf8(enc) && h.check_valid_utf8() && n.check_valid_utf8() {
        let count = if h.len() < n.len() {
            0
        } else {
            strings::count_matches_valid_utf8(h.as_bytes(), n.as_bytes())
        };
        return Some(Value::Int(to_i64(count)?));
    }
    if h.len() > LARGE || n.len() > LARGE {
        return None;
    }
    state(enc, |st| {
        st.mb_substr_count(h.as_bytes(), n.as_bytes(), enc)
    })
    .map(Value::Int)
}

/// Fresh ASCII-lowercased or uppercased `ZStr` (never `s.clone()` because
/// php-src `mb_strtolower`/`mb_strtoupper` at `mbstring.c:3082,3100` always
/// returns a fresh `zend_string`, observable via `debug_zval_dump()`).
fn ascii_case_fresh(s: &ZStr, lower: bool) -> Value {
    let out = if lower && s.is_known_ascii_lowercase() {
        ZStr::from_ascii(s.as_bytes())
    } else {
        let z = if lower {
            ZStr::from_slice_mapped(s.as_bytes(), php_mbstring::unicode::ascii_to_lower_in_place)
        } else {
            ZStr::from_slice_mapped(s.as_bytes(), php_mbstring::unicode::ascii_to_upper_in_place)
        };
        if !z.is_valid_utf8() {
            z.mark_valid_utf8();
        }
        z
    };
    Value::Str(out)
}

fn mb_strtoupper(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    if args.len() > 2 {
        return None;
    }
    let s = str_at(args, 0)?;
    let enc = opt_str(args, 1)?;
    if is_utf8(enc) && s.as_bytes().is_ascii() {
        if s.len() > LARGE && !super::strings::fits(super::strings::zstr_size(s.len())) {
            return None;
        }
        return Some(ascii_case_fresh(s, false));
    }
    if s.len() > LARGE {
        return None;
    }
    state(enc, |st| st.mb_strtoupper(s.as_bytes(), enc)).map(str_value)
}

fn mb_strtolower(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    if args.len() > 2 {
        return None;
    }
    let s = str_at(args, 0)?;
    let enc = opt_str(args, 1)?;
    if is_utf8(enc) && s.as_bytes().is_ascii() {
        if s.len() > LARGE && !super::strings::fits(super::strings::zstr_size(s.len())) {
            return None;
        }
        return Some(ascii_case_fresh(s, true));
    }
    if s.len() > LARGE {
        return None;
    }
    state(enc, |st| st.mb_strtolower(s.as_bytes(), enc)).map(str_value)
}

/// Mutable-slot `mb_strtolower` / `mb_strtoupper` (`rc == 1` in-place ASCII
/// fast path).
///
/// Observability invariants:
/// - Guarded by `is_utf8(enc)` (lock-free `INTERNAL_IS_UTF8`; non-UTF-8
///   encodings such as Turkish `ISO-8859-9` fall through to `MbState`) and
///   `s.as_bytes().is_ascii()` (non-ASCII UTF-8 falls through to Unicode case
///   mapping, including Greek final sigma `Σ`).
/// - On `rc == 1` (`ZStr::is_unique_counted`), stealing `args[0]` and mutating
///   in place via `to_ascii_lowercase_owned` / `to_ascii_uppercase_owned`
///   preserves `rc == 1` (invisible to `debug_zval_dump()`), invalidates cached
///   hash & `F_LOWER` on change (setting `F_LOWER` on lowercase), and ensures
///   `F_VALID_UTF8` is set.
/// - On `rc >= 2` / interned / inline, returns a fresh `ZStr` via
///   [`ascii_case_fresh`] (never `s.clone()`, matching php-src
///   `mbstring.c:3082,3100`).
/// - Never mutates or steals `args[0]` before every guard succeeds.
fn case_mut(args: &mut [Value], lower: bool) -> Option<Value> {
    if args.is_empty() || args.len() > 2 {
        return None;
    }
    let ascii_utf8 = {
        let s = args[0].as_str()?;
        let enc = opt_str_val(args, 1)?;
        is_utf8(enc) && s.as_bytes().is_ascii()
    };
    if ascii_utf8 {
        if let Some(owned) = steal_unique_str(&mut args[0]) {
            let out = if lower {
                owned.to_ascii_lowercase_owned()
            } else {
                owned.to_ascii_uppercase_owned()
            };
            if !out.is_valid_utf8() {
                out.mark_valid_utf8();
            }
            return Some(Value::Str(out));
        }
        let s = args[0].as_str()?;
        if s.len() > LARGE && !super::strings::fits(super::strings::zstr_size(s.len())) {
            return None;
        }
        return Some(ascii_case_fresh(s, lower));
    }
    let s = args[0].as_str()?;
    let enc = opt_str_val(args, 1)?;
    if s.len() > LARGE {
        return None;
    }
    if lower {
        state(enc, |st| st.mb_strtolower(s.as_bytes(), enc)).map(str_value)
    } else {
        state(enc, |st| st.mb_strtoupper(s.as_bytes(), enc)).map(str_value)
    }
}

fn mb_strtolower_mut(_vm: &Vm, args: &mut [Value]) -> Option<Value> {
    case_mut(args, true)
}

fn mb_strtoupper_mut(_vm: &Vm, args: &mut [Value]) -> Option<Value> {
    case_mut(args, false)
}

/// `s` itself where the library's result borrows it (C's
/// `zend_string_copy`), else a new string of the result.
fn shared_or_new(s: &ZStr, r: Cow<'_, [u8]>) -> Value {
    match r {
        Cow::Borrowed(_) => Value::Str(s.clone()),
        Cow::Owned(v) => str_value(v),
    }
}

/// `mb_ucfirst`/`mb_lcfirst($string, $encoding = null)`: the input itself
/// when its first character is unchanged.
fn first_case(
    args: &[&Value],
    f: impl for<'a> FnOnce(&mut MbState, &'a [u8], Option<&[u8]>) -> MbResult<Cow<'a, [u8]>>,
) -> Option<Value> {
    if args.len() > 2 {
        return None;
    }
    let s = str_at(args, 0)?;
    let enc = opt_str(args, 1)?;
    if s.len() > LARGE {
        return None;
    }
    state(enc, |st| {
        f(st, s.as_bytes(), enc).map(|r| shared_or_new(s, r))
    })
}

fn mb_ucfirst(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    first_case(args, MbState::mb_ucfirst)
}

fn mb_lcfirst(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    first_case(args, MbState::mb_lcfirst)
}

/// `mb_convert_case($string, $mode, $encoding = null)`.
fn mb_convert_case(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    if args.len() > 3 || args.len() < 2 {
        return None;
    }
    let s = str_at(args, 0)?;
    let mode = int_or(args, 1, 0)?;
    let enc = opt_str(args, 2)?;
    if s.len() > LARGE {
        return None;
    }
    state(enc, |st| st.mb_convert_case(s.as_bytes(), mode, enc)).map(str_value)
}

/// `mb_str_pad($string, $length, $pad_string = " ", $pad_type = STR_PAD_RIGHT,
/// $encoding = null)`.
fn mb_str_pad(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    if args.len() > 5 || args.len() < 2 {
        return None;
    }
    let s = str_at(args, 0)?;
    let len = int_or(args, 1, 0)?;
    let pad = match args.get(2).map(|v| v.kind()) {
        None => b" ".as_slice(),
        Some(Kind::Str(p)) => p.as_bytes(),
        _ => return None,
    };
    let ty = int_or(args, 3, strings::STR_PAD_RIGHT)?;
    let enc = opt_str(args, 4)?;
    if s.len() > LARGE || len > to_i64(LARGE)? {
        return None;
    }
    let sb = s.as_bytes();
    if is_utf8(enc) {
        let input_length = if sb.is_ascii() {
            sb.len()
        } else if s.is_valid_utf8() {
            strings::fast_strlen_utf8(sb)
        } else {
            strings::get_strlen(sb, php_mbstring::encoding::utf8())
        };
        let target = usize::try_from(len).unwrap_or(0);
        if len < 0 || target <= input_length {
            return Some(Value::Str(s.clone()));
        }
        if let [p] = pad {
            if p.is_ascii() && (strings::STR_PAD_LEFT..=strings::STR_PAD_BOTH).contains(&ty) {
                let num = target - input_length;
                let left = match ty {
                    strings::STR_PAD_RIGHT => 0,
                    strings::STR_PAD_LEFT => num,
                    _ => num / 2,
                };
                let mut out = Vec::with_capacity(sb.len() + num);
                out.resize(left, *p);
                out.extend_from_slice(sb);
                out.resize(sb.len() + num, *p);
                let z = ZStr::new(out);
                if s.is_valid_utf8() {
                    z.mark_valid_utf8();
                }
                return Some(Value::Str(z));
            }
        }
    }
    state(enc, |st| st.mb_str_pad(sb, len, pad, ty, enc)).map(str_value)
}

/// `mb_strimwidth($string, $start, $width, $trim_marker = "", $encoding = null)`.
fn mb_strimwidth(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    if args.len() > 5 || args.len() < 3 {
        return None;
    }
    let s = str_at(args, 0)?;
    let (start, width) = (int_or(args, 1, 0)?, int_or(args, 2, 0)?);
    let marker = match args.get(3).map(|v| v.kind()) {
        None => ZStr::empty(),
        Some(Kind::Str(m)) => m.clone(),
        _ => return None,
    };
    let enc = opt_str(args, 4)?;
    if s.len() > LARGE || marker.len() > LARGE {
        return None;
    }
    state(enc, |st| {
        let r = st.mb_strimwidth(s.as_bytes(), start, width, marker.as_bytes(), enc)?;
        // The input or the marker itself where C returns that argument.
        Ok(match r {
            Cow::Borrowed(b) if std::ptr::eq(b.as_ptr(), s.as_bytes().as_ptr()) => {
                Value::Str(s.clone())
            }
            Cow::Borrowed(_) => Value::Str(marker.clone()),
            Cow::Owned(v) => str_value(v),
        })
    })
}

/// `mb_ord($string, $encoding = null)`.
fn mb_ord(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    if args.len() > 2 {
        return None;
    }
    let s = str_at(args, 0)?;
    let enc = opt_str(args, 1)?;
    state(enc, |st| st.mb_ord(s.as_bytes(), enc)).map(int_or_false)
}

/// `mb_chr($codepoint, $encoding = null)`.
fn mb_chr(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    if args.len() > 2 || args.is_empty() {
        return None;
    }
    let cp = int_or(args, 0, 0)?;
    let enc = opt_str(args, 1)?;
    if is_utf8(enc) {
        let Some(ch) = u32::try_from(cp).ok().and_then(char::from_u32) else {
            return Some(Value::Bool(false));
        };
        let z = ZStr::from(ch.encode_utf8(&mut [0; 4]).as_bytes());
        z.mark_valid_utf8();
        return Some(Value::Str(z));
    }
    state(enc, |st| st.mb_chr(cp, enc)).map(str_or_false)
}

/// `mb_scrub($string, $encoding = null)`: a string known to be valid UTF-8
/// is returned itself (`RETURN_STR_COPY`).
///
/// Observability invariants (UTF-8 lock-free fast path):
/// - Guarded by `is_utf8(enc)` and `s.is_valid_utf8()`: php-src
///   `PHP_FUNCTION(mb_scrub)` (`mbstring.c:6344-6347`) immediately executes
///   `RETURN_STR_COPY(str)` without allocating or touching `illegalchars`.
/// - Strings without `F_VALID_UTF8` fall through to conversion because php-src
///   returns a fresh `zend_string` (observable via `debug_zval_dump()`).
fn mb_scrub(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    if args.len() > 2 {
        return None;
    }
    let s = str_at(args, 0)?;
    let enc = opt_str(args, 1)?;
    if is_utf8(enc) && s.is_valid_utf8() {
        return Some(Value::Str(s.clone()));
    }
    if s.len() > LARGE {
        return None;
    }
    state(enc, |st| {
        let encoding = st.get_encoding(enc, 2, "encoding")?;
        if encoding.is_utf8() && s.is_valid_utf8() {
            return Ok(Value::Str(s.clone()));
        }
        let z = ZStr::new(st.convert_ex(s.as_bytes(), encoding, encoding));
        if encoding.is_utf8() {
            z.mark_valid_utf8();
        }
        Ok(Value::Str(z))
    })
}

/// `mb_str_split($string, $length = 1, $encoding = null)`.
fn mb_str_split(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    if args.len() > 3 {
        return None;
    }
    let s = str_at(args, 0)?;
    let len = int_or(args, 1, 1)?;
    let enc = opt_str(args, 2)?;
    if s.len() > LARGE {
        return None;
    }
    if (1..=to_i64(LARGE)?).contains(&len) && s.is_ascii() && is_utf8(enc) {
        // Nothing to split: the shared empty array (`RETURN_EMPTY_ARRAY`).
        if s.is_empty() {
            return Some(Value::Array(ZArray::new()));
        }
        let step = usize::try_from(len).ok()?;
        return Some(Value::Array(ZArray::from_list_sized(
            s.len().div_ceil(step),
            s.as_bytes().chunks(step).map(|p| Value::Str(ZStr::from(p))),
        )));
    }
    let parts = state(enc, |st| st.mb_str_split(s.as_bytes(), len, enc))?;
    if parts.is_empty() {
        return Some(Value::Array(ZArray::new()));
    }
    Some(Value::Array(ZArray::from_values(
        parts.into_iter().map(|p| Value::Str(ZStr::from(p))),
    )))
}

/// `mb_check_encoding($value, $encoding = null)` of a string.
///
/// Observability invariants (UTF-8 lock-free fast path):
/// - Guarded by `args.len() <= 2` and `args[0]` being a string (0-arg
///   deprecated form, `null`, and arrays bail to the framed handler).
/// - Guarded by `is_utf8(enc)` (lock-free `INTERNAL_IS_UTF8`).
/// - On valid UTF-8, caches `F_VALID_UTF8` on `s` identically to php-src
///   `mb_check_str_encoding`, with zero `RefCell` borrows and zero allocations.
fn mb_check_encoding(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    if args.len() > 2 {
        return None;
    }
    let s = str_at(args, 0)?;
    let enc = opt_str(args, 1)?;
    if is_utf8(enc) {
        if s.is_valid_utf8() {
            return Some(Value::Bool(true));
        }
        let ok = std::str::from_utf8(s.as_bytes()).is_ok();
        if ok {
            s.mark_valid_utf8();
        }
        return Some(Value::Bool(ok));
    }
    if s.len() > LARGE {
        return None;
    }
    state(enc, |st| st.mb_check_encoding(s.as_bytes(), enc)).map(Value::Bool)
}

/// `mb_trim`, `mb_ltrim` and `mb_rtrim($string, $characters = null, $encoding = null)`.
fn trim_sides(args: &[&Value], left: bool, right: bool) -> Option<Value> {
    if args.len() > 3 {
        return None;
    }
    let s = str_at(args, 0)?;
    let (chars, enc) = (opt_str(args, 1)?, opt_str(args, 2)?);
    let bytes = s.as_bytes();
    if is_utf8(enc) && (s.is_valid_utf8() || bytes.is_ascii()) {
        if let Some((start, end)) = strings::trim_range_valid_utf8_ascii(bytes, chars, left, right)
        {
            let new_len = end - start;
            if new_len == bytes.len() {
                return Some(Value::Str(s.clone()));
            }
            if new_len == 0 {
                return Some(Value::Str(ZStr::empty()));
            }
            if new_len > LARGE && !super::strings::fits(super::strings::zstr_size(new_len)) {
                return None;
            }
            let out = ZStr::new(&bytes[start..end]);
            if !out.is_valid_utf8() {
                out.mark_valid_utf8();
            }
            return Some(Value::Str(out));
        }
    }
    if s.len() > LARGE || chars.is_some_and(|c| c.len() > LARGE) {
        return None;
    }
    state(enc, |st| {
        st.mb_trim_sides(bytes, chars, enc, left, right)
            .map(|r| shared_or_new(s, r))
    })
}

fn mb_trim(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    trim_sides(args, true, true)
}

fn mb_ltrim(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    trim_sides(args, true, false)
}

fn mb_rtrim(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    trim_sides(args, false, true)
}

/// Mutable-slot `mb_trim` / `mb_ltrim` / `mb_rtrim` (`rc == 1` in-place
/// trailing shrink + zero-`Vec<u32>` ASCII/UTF-8 trim).
///
/// Observability invariants:
/// - Guarded by `is_utf8(enc)` (lock-free `INTERNAL_IS_UTF8`) and
///   `s.is_valid_utf8() || bytes.is_ascii()` (invalid UTF-8 bails to
///   `mb_trim_sides` because php-src substitutes invalid sequences when any
///   trimming occurs).
/// - Guarded by `trim_range_valid_utf8_ascii`: for `characters == None`, uses
///   php-src's exact 7 ASCII default whitespace bytes (`\0`, `\t`, `\n`,
///   `\x0B`, `\x0C`, `\r`, `' '`) and bails (`None`) whenever a trimmed-side
///   boundary byte is `>= 0x80` (could be Unicode whitespace such as U+00A0,
///   U+2000..=U+200A, or U+3000); for `Some(chars)`, bails if `!chars.is_ascii()`.
/// - Nothing trimmed returns `s.clone()` (or steals `rc == 1`), matching
///   php-src's `zend_string_copy(str)`.
/// - All trimmed returns `ZStr::empty()`, matching php-src's
///   `ZSTR_EMPTY_ALLOC()`.
/// - Trailing-only trim (`start == 0`) on `rc == 1` steals `args[0]` and calls
///   `shrink_in_place(end)` (preserving `rc == 1`, zero allocs, marking
///   `F_VALID_UTF8`).
/// - Never steals or mutates `args[0]` before every guard succeeds.
fn trim_sides_mut(args: &mut [Value], left: bool, right: bool) -> Option<Value> {
    if args.is_empty() || args.len() > 3 {
        return None;
    }
    let fast = {
        let s = args[0].as_str()?;
        let chars = opt_str_val(args, 1)?;
        let enc = opt_str_val(args, 2)?;
        let bytes = s.as_bytes();
        if is_utf8(enc) && (s.is_valid_utf8() || bytes.is_ascii()) {
            strings::trim_range_valid_utf8_ascii(bytes, chars, left, right)
                .map(|(start, end)| (bytes.len(), start, end))
        } else {
            None
        }
    };
    if let Some((s_len, start, end)) = fast {
        let new_len = end - start;
        if new_len == s_len {
            return Some(Value::Str(steal_unique_str(&mut args[0]).unwrap_or_else(
                || args[0].as_str().map_or_else(ZStr::empty, ZStr::clone),
            )));
        }
        if new_len == 0 {
            return Some(Value::Str(ZStr::empty()));
        }
        if start == 0 {
            if let Some(mut owned) = steal_unique_str(&mut args[0]) {
                owned.shrink_in_place(end);
                if !owned.is_valid_utf8() {
                    owned.mark_valid_utf8();
                }
                return Some(Value::Str(owned));
            }
        }
        if new_len > LARGE && !super::strings::fits(super::strings::zstr_size(new_len)) {
            return None;
        }
        let bytes = args[0].as_str()?.as_bytes();
        let out = ZStr::new(&bytes[start..end]);
        if !out.is_valid_utf8() {
            out.mark_valid_utf8();
        }
        return Some(Value::Str(out));
    }
    let s = args[0].as_str()?;
    let chars = opt_str_val(args, 1)?;
    let enc = opt_str_val(args, 2)?;
    if s.len() > LARGE || chars.is_some_and(|c| c.len() > LARGE) {
        return None;
    }
    state(enc, |st| {
        st.mb_trim_sides(s.as_bytes(), chars, enc, left, right)
            .map(|r| shared_or_new(s, r))
    })
}

fn mb_trim_mut(_vm: &Vm, args: &mut [Value]) -> Option<Value> {
    trim_sides_mut(args, true, true)
}

fn mb_ltrim_mut(_vm: &Vm, args: &mut [Value]) -> Option<Value> {
    trim_sides_mut(args, true, false)
}

fn mb_rtrim_mut(_vm: &Vm, args: &mut [Value]) -> Option<Value> {
    trim_sides_mut(args, false, true)
}

/// Whether `args` call a getter (no argument, or `null`).
fn is_getter(args: &[&Value]) -> bool {
    matches!(args, [] | [_]) && args.first().is_none_or(|v| v.is_null())
}

/// `mb_internal_encoding()`.
fn mb_internal_encoding(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    if !is_getter(args) {
        return None;
    }
    if php_mbstring::state::internal_is_utf8() {
        return Some(Value::from("UTF-8"));
    }
    php_mbstring::state::try_with_request(|st| Value::from(st.mb_internal_encoding_get()))
}

/// `mb_language()`.
fn mb_language(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    if !is_getter(args) {
        return None;
    }
    php_mbstring::state::try_with_request(|st| Value::from(st.mb_language_get()))
}

/// `mb_substitute_character()`.
fn mb_substitute_character(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    use php_mbstring::SubstituteChar;
    if !is_getter(args) {
        return None;
    }
    php_mbstring::state::try_with_request(|st| match st.mb_substitute_character_get() {
        SubstituteChar::None => Value::from("none"),
        SubstituteChar::Long => Value::from("long"),
        SubstituteChar::Entity => Value::from("entity"),
        SubstituteChar::Char(c) => Value::Int(i64::from(c)),
    })
}

/// Whether ASCII text is the same bytes in `enc`.
fn ascii_transparent(enc: &Encoding) -> bool {
    matches!(
        enc.no,
        EncodingNo::Utf8 | EncodingNo::Ascii | EncodingNo::Iso8859_1
    )
}

/// Whether `enc` is one of the four deprecated encodings (`Base64`, `QPrint`,
/// `HTML-ENTITIES`, `Uuencode`), which must bail to the framed handler.
fn is_deprecated_enc(enc: &Encoding) -> bool {
    matches!(
        enc.no,
        EncodingNo::Base64 | EncodingNo::Qprint | EncodingNo::HtmlEnt | EncodingNo::Uuencode
    )
}

/// General non-UTF-8-to-UTF-8 path for `mb_convert_encoding`.
fn mb_convert_encoding_general(s: &ZStr, to: &ZStr, from: Option<&[u8]>) -> Option<Value> {
    state(Some(to.as_bytes()), |st| {
        if from.is_some_and(|f| !st.encoding_resolves_quietly(f)) {
            return Ok(None);
        }
        let Some((to_enc, from_enc)) = st.convert_encoding_pair(to.as_bytes(), from)? else {
            return Ok(None);
        };
        if is_deprecated_enc(to_enc) || is_deprecated_enc(from_enc) {
            return Ok(None);
        }
        let unchanged = if to_enc.is_utf8() && from_enc.is_utf8() {
            s.is_valid_utf8() || std::str::from_utf8(s.as_bytes()).is_ok()
        } else {
            ascii_transparent(to_enc) && ascii_transparent(from_enc) && s.as_bytes().is_ascii()
        };
        if unchanged {
            // C converts into a new string even when no byte changes.
            let out = ZStr::new(s.as_bytes());
            if to_enc.is_utf8() && !out.is_valid_utf8() {
                out.mark_valid_utf8();
            }
            return Ok(Some(Value::Str(out)));
        }
        let illegal = st.illegalchars;
        let out = st.convert_ex(s.as_bytes(), to_enc, from_enc);
        if st.illegalchars != illegal {
            st.illegalchars = illegal;
            return Ok(None);
        }
        let z = ZStr::from(out);
        if to_enc.is_utf8() && !z.is_valid_utf8() {
            z.mark_valid_utf8();
        }
        Ok(Some(Value::Str(z)))
    })
    .flatten()
}

/// `mb_convert_encoding($string, $to_encoding, $from_encoding = null)` of a
/// string, to and from single plain encoding names (ref:
/// `ext/mbstring/mbstring.c`). A conversion that finds an illegal
/// character counts it, so it is the handler's.
fn mb_convert_encoding(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    if args.len() < 2 || args.len() > 3 {
        return None;
    }
    let s = str_at(args, 0)?;
    let to = str_at(args, 1)?;
    let from = opt_str(args, 2)?;
    if is_utf8(Some(to.as_bytes())) && is_utf8(from) {
        if !s.is_valid_utf8() && std::str::from_utf8(s.as_bytes()).is_err() {
            return None;
        }
        if s.len() > LARGE && !super::strings::fits(super::strings::zstr_size(s.len())) {
            return None;
        }
        let out = ZStr::new(s.as_bytes());
        if !out.is_valid_utf8() {
            out.mark_valid_utf8();
        }
        return Some(Value::Str(out));
    }
    mb_convert_encoding_general(s, to, from)
}

/// Mutable-slot `mb_convert_encoding($string, $to_encoding, $from_encoding = null)`.
///
/// Observability invariants:
/// - Guarded by `args.len() == 2 | 3`, string `$string`, string `$to`, and
///   `null`/omitted/string `$from` (array `$string` or array `$from` bails).
/// - Lock-free UTF-8 -> UTF-8 fast path requires `is_utf8(Some(to))` and
///   `is_utf8(from)` (so deprecated `Base64`/`QPrint`/`HTML-ENTITIES`/
///   `Uuencode`, encoding lists, and `last_used_encoding` deprecation
///   conflicts all bail) and valid UTF-8 (`s.is_valid_utf8()` or
///   `from_utf8(s).is_ok()`; invalid UTF-8 bails so `illegalchars` is
///   incremented by the handler).
/// - On `rc == 1` (`steal_unique_str`), steals and returns `args[0]` in place
///   with `F_VALID_UTF8` set (0 allocs; `rc` stays `1`, invisible to
///   `debug_zval_dump()`).
/// - On `rc >= 2` / interned / inline, returns a fresh `ZStr::new` with
///   `F_VALID_UTF8` set (never `s.clone()`, and never mutates input `s`'s
///   `F_VALID_UTF8`, matching php-src `mbstring.c:3016`).
fn mb_convert_encoding_mut(_vm: &Vm, args: &mut [Value]) -> Option<Value> {
    if args.len() < 2 || args.len() > 3 {
        return None;
    }
    let utf8_fast = {
        let s = args[0].as_str()?;
        let to = args[1].as_str()?;
        let from = opt_str_val(args, 2)?;
        if is_utf8(Some(to.as_bytes())) && is_utf8(from) {
            if !s.is_valid_utf8() && std::str::from_utf8(s.as_bytes()).is_err() {
                // Invalid UTF-8 must run substitution and update `illegalchars`.
                return None;
            }
            true
        } else {
            false
        }
    };
    if utf8_fast {
        if let Some(owned) = steal_unique_str(&mut args[0]) {
            if !owned.is_valid_utf8() {
                owned.mark_valid_utf8();
            }
            return Some(Value::Str(owned));
        }
        let s = args[0].as_str()?;
        if s.len() > LARGE && !super::strings::fits(super::strings::zstr_size(s.len())) {
            return None;
        }
        let out = ZStr::new(s.as_bytes());
        if !out.is_valid_utf8() {
            out.mark_valid_utf8();
        }
        return Some(Value::Str(out));
    }
    let s = args[0].as_str()?;
    let to = args[1].as_str()?;
    let from = opt_str_val(args, 2)?;
    mb_convert_encoding_general(s, to, from)
}

/// `mb_detect_encoding($string, $encodings = null, $strict = false)` with a
/// comma-separated string (or the default order) of encodings.
fn mb_detect_encoding(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    if args.len() > 3 {
        return None;
    }
    let s = str_at(args, 0)?;
    let list = opt_str(args, 1)?;
    let strict = match args.get(2).map(|v| v.kind()) {
        None => None,
        Some(Kind::Bool(b)) => Some(*b),
        Some(_) => return None,
    };
    state(None, |st| {
        st.mb_detect_encoding(s.as_bytes(), list.map(EncodingList::Str), strict, false)
    })
    .map(|name| name.map_or(Value::Bool(false), Value::from))
}

/// `mb_strwidth($string, $encoding = null)` (listed with the last group,
/// which has room).
pub(super) fn mb_strwidth(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    if args.len() > 2 {
        return None;
    }
    let s = str_at(args, 0)?;
    let enc = opt_str(args, 1)?;
    if s.is_ascii() && is_utf8(enc) {
        return Some(Value::Int(to_i64(s.len())?));
    }
    state(enc, |st| st.mb_strwidth(s.as_bytes(), enc)).map(Value::Int)
}

thread_local! {
    /// Cached permanently immutable `mb_list_encodings()` array (shared with
    /// `php-ext-mbstring` so `is_all_encodings` pointer-equality matches).
    static ALL_ENCODINGS: std::cell::OnceCell<ZArray> = const { std::cell::OnceCell::new() };
    /// Cached permanently immutable `mb_encoding_aliases($enc)` results keyed
    /// by the raw lookup encoding name (small linear cache — scripts typically
    /// query a handful of encodings).
    static ALIASES_CACHE: std::cell::RefCell<Vec<(ZStr, ZArray)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Cached immutable `mb_list_encodings()` array (`IS_ARRAY_IMMUTABLE`: zero
/// refcount ops, zero per-call allocations).
#[must_use]
pub fn all_encodings_cached() -> ZArray {
    ALL_ENCODINGS.with(|c| {
        c.get_or_init(|| {
            debug_assert!(!php_memlimit::in_kept(), "the list outlives the scripts");
            php_memlimit::persistent(|| {
                let raw = ZArray::from_values(
                    php_mbstring::state::mb_list_encodings()
                        .into_iter()
                        .map(Value::from),
                );
                raw.to_immutable_persistent().unwrap_or(raw)
            })
        })
        .clone()
    })
}

/// Whether `arr` is the cached array returned by [`all_encodings_cached`].
#[must_use]
pub fn is_all_encodings_cached(arr: &ZArray) -> bool {
    ALL_ENCODINGS.with(|c| c.get().is_some_and(|a| ZArray::ptr_eq(a, arr)))
}

/// `mb_encoding_aliases($encoding)` backed by an immutable persistent cache.
pub(crate) fn mb_encoding_aliases_cached(name: &ZStr) -> Option<ZArray> {
    let bytes = name.as_bytes();
    if let Some(hit) = ALIASES_CACHE.with(|c| {
        let v = c.borrow();
        v.iter()
            .find(|(k, _)| k.as_bytes() == bytes)
            .map(|(_, a)| a.clone())
    }) {
        return Some(hit);
    }
    let aliases = state(None, |st| st.encoding_aliases(bytes))?;
    debug_assert!(!php_memlimit::in_kept(), "the list outlives the scripts");
    let arr = php_memlimit::persistent(|| {
        let raw = ZArray::from_list_sized(
            aliases.len(),
            aliases.iter().map(|a| Value::Str(ZStr::from(a.as_bytes()))),
        );
        raw.to_immutable_persistent().unwrap_or(raw)
    });
    ALIASES_CACHE.with(|c| {
        let mut v = c.borrow_mut();
        if v.len() < 64 {
            // (Not interned: it outlives a restart of opcache's segment.)
            let key = php_memlimit::persistent(|| ZStr::new(bytes));
            v.push((key, arr.clone()));
        }
    });
    Some(arr)
}

/// `mb_encoding_aliases($encoding)`.
pub(super) fn mb_encoding_aliases(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    if args.len() != 1 {
        return None;
    }
    let name = str_at(args, 0)?;
    mb_encoding_aliases_cached(name).map(Value::Array)
}

/// Direct `mb_ord($string, $encoding = null)` helper for `zend_icall_mb_ord`.
pub(crate) fn mb_ord_fast(s: &ZStr, enc: Option<&[u8]>) -> Option<Value> {
    let b = s.as_bytes();
    if !b.is_empty() && b[0] < 0x80 && is_utf8(enc) {
        return Some(Value::Int(i64::from(b[0])));
    }
    state(enc, |st| st.mb_ord(b, enc)).map(|r| match r {
        Some(cp) => Value::Int(cp),
        None => Value::Bool(false),
    })
}

/// `mb_convert_kana($string, $mode = "KV", $encoding = null)` of ASCII text
/// under a mode that only converts kana: the text itself.
pub(super) fn mb_convert_kana(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    if args.is_empty() || args.len() > 3 {
        return None;
    }
    let s = str_at(args, 0)?;
    let mode = opt_str(args, 1)?;
    let enc = opt_str(args, 2)?;
    let kana_only = match mode {
        None => true,
        Some(m) => matches!(
            m,
            b"" | b"KV" | b"K" | b"V" | b"k" | b"h" | b"H" | b"c" | b"C"
        ),
    };
    if !kana_only || !s.is_ascii() || !is_utf8(enc) {
        return None;
    }
    // The encoding must be one the handler accepts without a diagnostic.
    state(enc, |_| Ok(()))?;
    // A new string even with nothing converted (`jp_kana_convert`).
    Some(Value::Str(ZStr::new(s.as_bytes())))
}

pub(super) const MUT_ENTRIES: &[MutEntry] = &[
    (b"mb_strtolower", mb_strtolower_mut),
    (b"mb_strtoupper", mb_strtoupper_mut),
    (b"mb_convert_encoding", mb_convert_encoding_mut),
    (b"mb_trim", mb_trim_mut),
    (b"mb_ltrim", mb_ltrim_mut),
    (b"mb_rtrim", mb_rtrim_mut),
];

pub(super) const ENTRIES: &[Entry] = &[
    (b"mb_strlen", mb_strlen),
    (b"mb_substr", mb_substr),
    (b"mb_strpos", mb_strpos),
    (b"mb_strrpos", mb_strrpos),
    (b"mb_stripos", mb_stripos),
    (b"mb_strripos", mb_strripos),
    (b"mb_strstr", mb_strstr),
    (b"mb_strrchr", mb_strrchr),
    (b"mb_stristr", mb_stristr),
    (b"mb_strrichr", mb_strrichr),
    (b"mb_substr_count", mb_substr_count),
    (b"mb_strtoupper", mb_strtoupper),
    (b"mb_strtolower", mb_strtolower),
    (b"mb_convert_case", mb_convert_case),
    (b"mb_ucfirst", mb_ucfirst),
    (b"mb_lcfirst", mb_lcfirst),
    (b"mb_str_pad", mb_str_pad),
    (b"mb_strimwidth", mb_strimwidth),
    (b"mb_ord", mb_ord),
    (b"mb_chr", mb_chr),
    (b"mb_scrub", mb_scrub),
    (b"mb_str_split", mb_str_split),
    (b"mb_check_encoding", mb_check_encoding),
    (b"mb_trim", mb_trim),
    (b"mb_ltrim", mb_ltrim),
    (b"mb_rtrim", mb_rtrim),
    (b"mb_internal_encoding", mb_internal_encoding),
    (b"mb_language", mb_language),
    (b"mb_substitute_character", mb_substitute_character),
    (b"mb_convert_encoding", mb_convert_encoding),
    (b"mb_detect_encoding", mb_detect_encoding),
];
