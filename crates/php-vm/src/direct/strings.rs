// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Direct leaf builtins: functions of strings that give a string
//! (ref: `ext/standard/string.c`, `url.c`, `base64.c`).

use super::extra::{parse_html_encoding, warm_tables, Out};
use super::{str_value, Entry, MutEntry};
use crate::vm::Vm;
use php_runtime::string::{long_str_len, ZStrBuilder};
use php_runtime::Kind;
use php_runtime::{Value, ZArray, ZStr};
use php_stdstr::analysis::{self, WordCount};
use php_stdstr::error::Notices;
use php_stdstr::sink::ByteSink;
use php_stdstr::transform::{self, TrimMode};
use php_stdstr::{html, search, strip_tags};
use std::cell::Cell;

/// Steals the `ZStr` out of an owned argument slot when it is a uniquely held
/// counted block (`is_counted() && refcount() == 1`), replacing the slot with
/// `Value::Null`. Mutating or returning the stolen string preserves `rc == 1`,
/// invisible even to `debug_zval_dump()`.
#[inline]
pub(super) fn steal_unique_str(slot: &mut Value) -> Option<ZStr> {
    if slot.as_str().is_some_and(ZStr::is_unique_counted) {
        if let php_runtime::Owned::Str(s) = std::mem::replace(slot, Value::Null).into_owned() {
            return Some(s);
        }
    }
    None
}

thread_local! {
    /// Resolved default charset (`get_default_charset()`) cached per INI
    /// generation: `Some(cs)` when valid (no warning), `None` when
    /// unsupported (declined to the framed handler to emit its warning).
    static DEFAULT_CHARSET: Cell<(u64, Option<html::Charset>)> =
        const { Cell::new((u64::MAX, None)) };
}

/// Whether the memory limit allows `bytes` more: the handlers reserve
/// their result up front and raise the fatal error if it is over, so a
/// call that would not fit is left to them.
pub(super) fn fits(bytes: usize) -> bool {
    php_memlimit::would_fit(bytes)
}

/// The allocation size of a `zend_string` of `len` bytes.
pub(super) const fn zstr_size(len: usize) -> usize {
    len.saturating_add(32) & !7
}

/// The size of a packed array element holding an empty string.
pub(super) const ELEM_EMPTY: usize = 16 + zstr_size(0);

/// Returns the resolved default charset of the INI settings
/// (`get_default_charset()`), or `None` when the configured charset is
/// unsupported and must warn in the framed handler.
#[inline]
pub(super) fn default_charset(vm: &Vm) -> Option<html::Charset> {
    let generation = vm.ini.generation();
    DEFAULT_CHARSET.with(|cell| {
        let (cached_gen, cs) = cell.get();
        if cached_gen == generation {
            return cs;
        }
        resolve_default_charset(vm, generation, cell)
    })
}

#[cold]
#[inline(never)]
fn resolve_default_charset(
    vm: &Vm,
    generation: u64,
    cell: &Cell<(u64, Option<html::Charset>)>,
) -> Option<html::Charset> {
    let hint = html::effective_charset_hint(
        None,
        vm.ini.get("internal_encoding"),
        vm.ini.get("default_charset"),
    );
    let mut notices = Notices::new();
    let cs = html::determine_charset(hint, false, "", &mut notices);
    let valid = notices.is_empty().then_some(cs);
    cell.set((generation, valid));
    valid
}

/// `urlencode()` / `rawurlencode()` of `s`: a new string even when nothing
/// is escaped (`php_url_encode`).
fn url_encode(s: &ZStr, raw: bool) -> Value {
    let src = s.as_bytes();
    // (A longer one is counted and written in blocks.)
    if src.len() <= 32 {
        let mut buf = [0u8; 96];
        return match php_stdstr::url::url_encode_one_pass(src, raw, &mut buf) {
            None => Value::Str(ZStr::new(src)),
            Some(n) => Value::Str(ZStr::from(&buf[..n])),
        };
    }
    match php_stdstr::url::url_encoded_len(src, raw) {
        None => Value::Str(ZStr::new(src)),
        Some(len) => Value::Str(ZStr::build(len, |out| {
            php_stdstr::url::url_encode_to_slice(src, raw, out);
        })),
    }
}

/// A function of one string whose handler cannot report.
macro_rules! of_string {
    ($name:ident, $body:expr) => {
        fn $name(_vm: &Vm, args: &[&Value]) -> Option<Value> {
            let &[Kind::Str(s)] = php_runtime::Kinds::of(args).as_slice() else {
                return None;
            };
            let f: fn(&ZStr) -> Value = $body;
            Some(f(s))
        }
    };
}

of_string!(strrev, |s| {
    let src = s.as_bytes();
    Value::Str(ZStr::build(src.len(), |out| {
        for (o, &c) in out.iter_mut().zip(src.iter().rev()) {
            *o = c;
        }
    }))
});
of_string!(bin2hex, |s| {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let src = s.as_bytes();
    Value::Str(ZStr::build(src.len() * 2, |out| {
        for (pair, &b) in out.as_chunks_mut::<2>().0.iter_mut().zip(src) {
            pair[0] = HEX[usize::from(b >> 4)];
            pair[1] = HEX[usize::from(b & 15)];
        }
    }))
});
of_string!(str_rot13, |s| {
    let valid = s.is_valid_utf8();
    let out = ZStr::from_slice_mapped(s.as_bytes(), transform::str_rot13_in_place);
    if valid && !out.is_valid_utf8() {
        out.mark_valid_utf8();
    }
    Value::Str(out)
});
of_string!(base64_encode, |s| {
    let src = s.as_bytes();
    Value::Str(ZStr::build(
        php_stdstr::base64::encoded_len(src.len(), true),
        |out| php_stdstr::base64::base64_encode_to_slice(src, true, out),
    ))
});
of_string!(urlencode, |s| url_encode(s, false));
of_string!(rawurlencode, |s| url_encode(s, true));
of_string!(urldecode, |s| url_decode(s, true));
of_string!(rawurldecode, |s| url_decode(s, false));

fn url_decode(s: &ZStr, plus_is_space: bool) -> Value {
    let src = s.as_bytes();
    if src.is_empty() {
        return Value::Str(ZStr::empty());
    }
    if src.len() <= 256 {
        let mut buf = [0u8; 256];
        let n = php_stdstr::url::url_decode_to_slice(src, plus_is_space, &mut buf);
        return Value::Str(ZStr::from(&buf[..n]));
    }
    let mut out = Out(ZStrBuilder::new());
    php_stdstr::url::url_decode_into(src, plus_is_space, &mut out);
    Value::Str(out.0.finish())
}
of_string!(addslashes, |s| {
    // The result's length first, then written in place: one allocation.
    let src = s.as_bytes();
    match php_stdstr::slashes::addslashes_len(src) {
        Some(n) => Value::Str(ZStr::build(n, |out| {
            php_stdstr::slashes::addslashes_to_slice(src, out);
        })),
        None => Value::Str(s.clone()),
    }
});
// Nothing to strip or decode (no backslash, no `=`): a new string of the
// same bytes, as C copies the argument before working on it.
of_string!(stripslashes, |s| {
    let src = s.as_bytes();
    if php_stdstr::search::find_byte(src, b'\\').is_some() {
        let mut out = Out(ZStrBuilder::new());
        php_stdstr::slashes::stripslashes_into(src, &mut out);
        Value::Str(out.0.finish())
    } else {
        Value::Str(ZStr::new(src))
    }
});
of_string!(quoted_printable_decode, |s| {
    let src = s.as_bytes();
    if src.is_empty() {
        Value::Str(ZStr::empty())
    } else if php_stdstr::search::find_byte(src, b'=').is_none() {
        Value::Str(ZStr::new(src))
    } else {
        let mut out = Out(ZStrBuilder::new());
        php_stdstr::quoted_printable::quoted_printable_decode_into(src, &mut out);
        Value::Str(out.0.finish())
    }
});
of_string!(stripcslashes, |s| {
    let src = s.as_bytes();
    if php_stdstr::search::find_byte(src, b'\\').is_none() {
        Value::Str(ZStr::new(src))
    } else {
        let mut out = Out(ZStrBuilder::new());
        php_stdstr::slashes::stripcslashes_into(src, &mut out);
        Value::Str(out.0.finish())
    }
});
of_string!(quotemeta, |s| str_value(php_stdstr::slashes::quotemeta(
    s.as_bytes()
)));
of_string!(soundex, |s| str_value(analysis::soundex(s.as_bytes())));

/// `nl2br()` (ref: `ext/standard/string.c`).
fn nl2br(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let (s, xhtml) = match *php_runtime::Kinds::of(args).as_slice() {
        [Kind::Str(s)] => (s, true),
        [Kind::Str(s), Kind::Bool(b)] => (s, *b),
        _ => return None,
    };
    let b = s.as_bytes();
    let Some(first) = search::find_any_byte2(b, b'\n', b'\r') else {
        return Some(Value::Str(s.clone()));
    };
    let breaks = b[first..]
        .iter()
        .filter(|&&c| c == b'\n' || c == b'\r')
        .count();
    let tag = if xhtml { 6 } else { 4 };
    if !fits(zstr_size(
        b.len().saturating_add(breaks.saturating_mul(tag)),
    )) {
        return None;
    }
    // Written into the string's own block (an upper bound of its size:
    // a `\r\n` pair counted twice), as C writes its `zend_string`.
    let mut out = super::extra::Out(php_runtime::string::ZStrBuilder::with_capacity(
        b.len() + breaks * tag,
    ));
    transform::nl2br_from(b, first, xhtml, &mut out);
    Some(Value::Str(out.0.finish()))
}

/// `trim()`, `ltrim()`, `rtrim()` and `chop()` (ref: `ext/standard/string.c`
/// `php_trim_int`).
pub(super) fn trim_args(args: &[&Value], mode: TrimMode) -> Option<Value> {
    let (s, what) = match args {
        [s] => (s.as_str()?, None),
        [s, w] => (s.as_str()?, Some(w.as_str()?)),
        _ => return None,
    };
    let r = if let Some(w) = what {
        let mut n = Notices::new();
        let r = transform::trim(s.as_bytes(), Some(w.as_bytes()), mode, &mut n);
        if !n.is_empty() {
            return None;
        }
        r
    } else {
        transform::trim_default(s.as_bytes(), mode)
    };
    Some(Value::Str(if r.len() == s.len() {
        s.clone()
    } else if r.is_empty() {
        ZStr::empty()
    } else {
        ZStr::from(r)
    }))
}

/// `chop()`, the alias of `rtrim()`.
fn chop(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    trim_args(args, TrimMode::Right)
}

/// `basename()` (ref: `ext/standard/string.c` `php_basename`).
fn basename(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let (p, suffix) = match *php_runtime::Kinds::of(args).as_slice() {
        [Kind::Str(p)] => (p, &[][..]),
        [Kind::Str(p), Kind::Str(suf)] => (p, suf.as_bytes()),
        _ => return None,
    };
    // `php_basename`: a new string even of the whole path.
    let slice = transform::basename_slice(p.as_bytes(), suffix);
    Some(Value::Str(if slice.is_empty() {
        ZStr::empty()
    } else {
        ZStr::from(slice)
    }))
}

/// `str_word_count()` of format 0 or 1 without a character list (ref:
/// `ext/standard/string.c`).
fn str_word_count(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let (s, format) = match *php_runtime::Kinds::of(args).as_slice() {
        [Kind::Str(s)] => (s, 0),
        [Kind::Str(s), Kind::Int(f)] if matches!(*f, 0 | 1) => (s, *f),
        _ => return None,
    };
    if format == 1 {
        // Most words there can be, as the handler's reservation bounds them.
        let words = s.len().div_ceil(2);
        if !fits(words.saturating_mul(ELEM_EMPTY).saturating_add(s.len())) {
            return None;
        }
    }
    let mut n = Notices::new();
    let r = analysis::str_word_count(s.as_bytes(), format, None, &mut n);
    if !n.is_empty() {
        return None;
    }
    match r {
        Ok(WordCount::Count(c)) => Some(Value::Int(c)),
        Ok(WordCount::Words(w)) => Some(Value::Array(ZArray::from_values(
            w.into_iter().map(str_value),
        ))),
        _ => None,
    }
}

/// `base64_decode()` (ref: `ext/standard/base64.c`).
fn base64_decode(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let (s, strict) = match *php_runtime::Kinds::of(args).as_slice() {
        [Kind::Str(s)] => (s, false),
        [Kind::Str(s), Kind::Bool(b)] => (s, *b),
        _ => return None,
    };
    let src = s.as_bytes();
    if src.len() <= 340 {
        let mut buf = [0u8; 258];
        return Some(
            match php_stdstr::base64::base64_decode_to_slice(src, strict, &mut buf) {
                Some(n) => Value::Str(ZStr::from(&buf[..n])),
                None => Value::Bool(false),
            },
        );
    }
    let mut out = Out(ZStrBuilder::new());
    Some(
        if php_stdstr::base64::base64_decode_into(src, strict, &mut out) {
            Value::Str(out.0.finish())
        } else {
            Value::Bool(false)
        },
    )
}

/// `chunk_split()` with a positive length (ref: `ext/standard/string.c`).
fn chunk_split(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    const CRLF: &[u8] = b"\r\n";
    let (s, len, end) = match *php_runtime::Kinds::of(args).as_slice() {
        [Kind::Str(s)] => (s, 76, CRLF),
        [Kind::Str(s), Kind::Int(l)] => (s, *l, CRLF),
        [Kind::Str(s), Kind::Int(l), Kind::Str(e)] => (s, *l, e.as_bytes()),
        _ => return None,
    };
    if len <= 0 {
        return None;
    }
    let chunks = s.len() / usize::try_from(len).unwrap_or(usize::MAX) + 1;
    let alloc = s.len().saturating_add(chunks.saturating_mul(end.len()));
    if !fits(zstr_size(alloc)) {
        return None;
    }
    let cl = usize::try_from(len).unwrap_or(usize::MAX);
    Some(Value::Str(chunk_split_str(s.as_bytes(), cl, end)))
}

/// `convert_uuencode()` of a string whose encoding fits the memory limit
/// (a line of up to 61 bytes per 45 input bytes, `src.len() / 2 * 3 + 46`
/// reserved as the library does); a larger one is the framed call's.
pub(super) fn convert_uuencode(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let &[Kind::Str(s)] = php_runtime::Kinds::of(args).as_slice() else {
        return None;
    };
    let estimate = s.len().saturating_mul(2).saturating_add(64);
    if !fits(zstr_size(estimate)) {
        return None;
    }
    Some(str_value(php_stdstr::uuencode::convert_uuencode(
        s.as_bytes(),
    )))
}

/// `addcslashes()` of a character list without a `.` (no `a..z` range, so
/// `charmask` reports nothing): the result built at its exact size, a new
/// copy of the argument when nothing in it is escaped
/// (`php_addcslashes_str`), the argument itself for an empty list. A list
/// with a `.` (its range warnings) is the framed call's.
pub(super) fn addcslashes(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let &[Kind::Str(s), Kind::Str(chars)] = php_runtime::Kinds::of(args).as_slice() else {
        return None;
    };
    let list = chars.as_bytes();
    if php_stdstr::search::find_byte(list, b'.').is_some() {
        return None;
    }
    if s.is_empty() {
        return Some(Value::Str(ZStr::empty()));
    }
    if list.is_empty() {
        return Some(Value::Str(s.clone()));
    }
    let mut notices = php_stdstr::error::Notices::new();
    let mask = php_stdstr::analysis::charmask(list, "addcslashes", &mut notices);
    let src = s.as_bytes();
    Some(Value::Str(
        match php_stdstr::slashes::addcslashes_len(src, &mask) {
            Some(len) => ZStr::build(len, |dst| {
                php_stdstr::slashes::addcslashes_to_slice(src, &mask, dst);
            }),
            None => ZStr::new(src),
        },
    ))
}

/// `chunk_split_into`'s result written straight into the string, at its
/// exact size: past the end of the input, the input then `end`.
fn chunk_split_str(src: &[u8], cl: usize, end: &[u8]) -> ZStr {
    let size = if cl > src.len() {
        src.len() + end.len()
    } else {
        src.len() + src.len().div_ceil(cl) * end.len()
    };
    ZStr::build(size, |out| {
        let mut at = 0;
        let mut put = |p: &[u8]| {
            out[at..at + p.len()].copy_from_slice(p);
            at += p.len();
        };
        if cl > src.len() {
            put(src);
            put(end);
        } else {
            for chunk in src.chunks(cl) {
                put(chunk);
                put(end);
            }
        }
    })
}

/// `ucwords()` (ref: `ext/standard/string.c`).
fn ucwords(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let (s, custom) = match *php_runtime::Kinds::of(args).as_slice() {
        [Kind::Str(s)] => (s, None),
        [Kind::Str(s), Kind::Str(d)] => (s, Some(d)),
        _ => return None,
    };
    if s.is_empty() {
        return Some(Value::Str(ZStr::empty()));
    }
    let Some(delims) = custom else {
        return Some(Value::Str(ZStr::from_slice_mapped(s.as_bytes(), |b| {
            transform::ucwords_in_place(b, &transform::UCWORDS_DEFAULT_MASK);
        })));
    };
    let mut n = Notices::new();
    let mask = transform::ucwords_mask(delims.as_bytes(), &mut n);
    if !n.is_empty() {
        return None;
    }
    Some(Value::Str(ZStr::from_slice_mapped(s.as_bytes(), |b| {
        transform::ucwords_in_place(b, &mask);
    })))
}

/// `hex2bin()` of a valid hexadecimal string (ref: `ext/standard/string.c`).
fn hex2bin(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let &[Kind::Str(s)] = php_runtime::Kinds::of(args).as_slice() else {
        return None;
    };
    let mut n = Notices::new();
    let r = transform::hex2bin(s.as_bytes(), &mut n)?;
    n.is_empty().then(|| str_value(r))
}

/// `str_ireplace()` of three strings, without a count (ref:
/// `ext/standard/string.c` `php_str_replace_in_subject`).
fn str_ireplace(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let &[_, Kind::Str(_), Kind::Str(_)] = php_runtime::Kinds::of(args).as_slice() else {
        return None;
    };
    super::extra::replace_values(args, true)
}

/// `html_entity_decode()` with default or explicit UTF-8 encoding
/// (ref: `ext/standard/html.c`).
fn html_entity_decode(vm: &Vm, args: &[&Value]) -> Option<Value> {
    let (s, flags, explicit_cs) = match *args {
        [a0] => (a0.as_str()?, html::DEFAULT_FLAGS, None),
        [a0, a1] => (a0.as_str()?, a1.as_int()?, None),
        [a0, a1, a2] => (a0.as_str()?, a1.as_int()?, parse_html_encoding(a2)?),
        _ => return None,
    };
    let Some(first) = search::find_byte(s.as_bytes(), b'&') else {
        return Some(Value::Str(s.clone()));
    };
    let cs = explicit_cs.or_else(|| default_charset(vm))?;
    warm_tables();
    let valid_utf8 = cs == html::Charset::Utf8 && s.is_valid_utf8();
    // Written into the result string itself, not a `Vec` copied into one.
    let mut out = Out(ZStrBuilder::new());
    html::html_entity_decode_from_into(s.as_bytes(), first, flags, cs, &mut out);
    let res = out.0.finish();
    if valid_utf8 && !res.is_valid_utf8() {
        res.mark_valid_utf8();
    }
    Some(Value::Str(res))
}

/// `htmlentities()` with default or explicit UTF-8 encoding
/// (ref: `ext/standard/html.c`), writing straight into a `ZStrBuilder` with
/// zero intermediate `Vec<u8>`.
///
/// Observability invariants:
/// - Declines (`None`) on non-UTF-8 / NUL-containing explicit `$encoding`,
///   unsupported INI default charset, or partial-support multi-byte default
///   charsets (which emit an `E_NOTICE` in the framed handler).
/// - Empty `$string` returns `ZStr::empty()` before charset lookup (matching
///   `html.c:1590`).
/// - Returns `s.clone()` only on `Escaped::Unchanged` (reached when
///   `LIMIT_ALL` turns `all` off, e.g. `ENT_XML1` without `ENT_DISALLOWED`,
///   matching `zend_string_copy` at `html.c:1561`) and `ZStr::empty()` on
///   `Escaped::Empty`.
fn htmlentities(vm: &Vm, args: &[&Value]) -> Option<Value> {
    let (s, flags, explicit_cs, double_encode) = match *args {
        [a0] => (a0.as_str()?, html::DEFAULT_FLAGS, None, true),
        [a0, a1] => (a0.as_str()?, a1.as_int()?, None, true),
        [a0, a1, a2] => (a0.as_str()?, a1.as_int()?, parse_html_encoding(a2)?, true),
        [a0, a1, a2, a3] => (
            a0.as_str()?,
            a1.as_int()?,
            parse_html_encoding(a2)?,
            a3.as_bool()?,
        ),
        _ => return None,
    };
    if s.is_empty() {
        return Some(Value::Str(ZStr::empty()));
    }
    let cs = explicit_cs.or_else(|| default_charset(vm))?;
    if cs.partial_support() {
        return None;
    }
    warm_tables();
    let mut out = Out(ZStrBuilder::new());
    let r = html::htmlentities_into_charset(
        s.as_bytes(),
        flags,
        cs,
        double_encode,
        s.is_valid_utf8(),
        &mut out,
    );
    Some(Value::Str(match r.status {
        html::Escaped::Unchanged => {
            if r.valid_utf8 && !s.is_valid_utf8() {
                s.mark_valid_utf8();
            }
            s.clone()
        }
        html::Escaped::Written => {
            let res = out.0.finish();
            if r.valid_utf8 && !res.is_valid_utf8() {
                res.mark_valid_utf8();
            }
            res
        }
        html::Escaped::Empty => ZStr::empty(),
    }))
}

/// Adapts [`php_runtime::string::ZStrFill`] to [`ByteSink`] for known-length
/// zero-`Vec` writes (stack-inline for `<= 7` bytes, exact block for `>= 8`).
struct FillOut<'a, 'b>(&'a mut php_runtime::string::ZStrFill<'b>);

impl ByteSink for FillOut<'_, '_> {
    #[inline]
    fn init(&mut self, _capacity: usize) {}

    #[inline]
    fn push_byte(&mut self, b: u8) {
        self.0.push_byte(b);
    }

    #[inline]
    fn push_slice(&mut self, s: &[u8]) {
        self.0.push(s);
    }
}

/// `strtr($string, $from, $to)` of strings (`PHP_FUNCTION(strtr)` and
/// `ZEND_FRAMELESS_FUNCTION(strtr, 3)`): the empty string for an empty
/// subject, else `php_strtr_ex()`, which returns the subject itself
/// (`zend_string_copy`) when no byte changes (no `$from` byte occurs, for
/// one byte; no byte translates to another, for more) and a new string
/// otherwise (built directly into a `ZStr` with zero intermediate `Vec<u8>`).
pub(crate) fn strtr_chars(s: &ZStr, from: &[u8], to: &[u8]) -> ZStr {
    if s.is_empty() {
        return ZStr::empty();
    }
    let min_len = from.len().min(to.len());
    if min_len == 0 {
        return s.clone();
    }
    let src = s.as_bytes();
    if min_len == 1 {
        let (from_byte, to_byte) = (from[0], to[0]);
        let Some(first) = search::find_byte(src, from_byte) else {
            return s.clone();
        };
        if from_byte == to_byte {
            // `php_strtr_ex`: `trlen == 1` allocates a fresh string whenever
            // `ch_from` occurs, even when `ch_from == ch_to`.
            return ZStr::new(src);
        }
        let preserve_utf8 = s.is_valid_utf8() && from_byte < 0x80 && to_byte < 0x80;
        return ZStr::fill_exact(src.len(), preserve_utf8, |writer| {
            writer.push(&src[..first]);
            for &byte in &src[first..] {
                writer.push_byte(if byte == from_byte { to_byte } else { byte });
            }
        });
    }
    let (xlat, ascii_ok) = transform::strtr_build_table(from, to);
    let Some(first) = transform::strtr_first_change(src, &xlat) else {
        return s.clone();
    };
    let preserve_utf8 = s.is_valid_utf8() && ascii_ok;
    ZStr::fill_exact(src.len(), preserve_utf8, |writer| {
        let mut out = FillOut(writer);
        transform::strtr_table_from_into(src, first, &xlat, &mut out);
    })
}

/// `strtr($string, $from, $to)` and `strtr($string, $replace_pairs)`
/// (ref: `ext/standard/string.c`).
fn strtr(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    match *php_runtime::Kinds::of(args).as_slice() {
        [Kind::Str(s), Kind::Str(from), Kind::Str(to)] => {
            Some(Value::Str(strtr_chars(s, from.as_bytes(), to.as_bytes())))
        }
        [Kind::Str(s), Kind::Array(pairs)] => strtr_pairs(s, pairs),
        _ => None,
    }
}

/// `php_strtr_array()` where every replacement is a string and no key is
/// empty: the subject itself when nothing is replaced, else written straight
/// into a `ZStr` / `ZStrBuilder` with zero intermediate `Vec<u8>`.
#[allow(clippy::too_many_lines)]
pub(crate) fn strtr_pairs(s: &ZStr, pairs: &php_runtime::ZArray) -> Option<Value> {
    if s.is_empty() {
        return Some(Value::Str(ZStr::empty()));
    }
    if pairs.is_empty() {
        return Some(Value::Str(s.clone()));
    }
    if pairs.len() == 1 {
        let (key_ref, val_ref) = pairs.iter().next()?;
        let Kind::Str(val) = val_ref.kind() else {
            return None;
        };
        let mut int_buf = [0u8; php_runtime::string::LONG_MAX_LEN];
        let key: &[u8] = match key_ref.kind() {
            php_runtime::KeyRef::Str(ks) => {
                if ks.is_empty() {
                    return None;
                }
                ks.as_bytes()
            }
            php_runtime::KeyRef::Int(num) => php_runtime::string::format_long(*num, &mut int_buf),
        };
        let hay = s.as_bytes();
        let mut count = 0usize;
        let mut scan = 0usize;
        while let Some(rel) = search::memnstr(&hay[scan..], key) {
            count += 1;
            scan += rel + key.len();
        }
        if count == 0 {
            return Some(Value::Str(s.clone()));
        }
        let grown = hay
            .len()
            .saturating_add(count.saturating_mul(val.len().saturating_sub(key.len())));
        if !fits(zstr_size(grown)) {
            return None;
        }
        let out_len =
            grown.saturating_sub(count.saturating_mul(key.len().saturating_sub(val.len())));
        if key.len() == hay.len() {
            if out_len == 0 {
                return Some(Value::Str(ZStr::empty()));
            }
            if out_len == 1 {
                return Some(Value::Str(ZStr::from_byte(val.as_bytes()[0])));
            }
        }
        return Some(Value::Str(ZStr::fill_exact(out_len, false, |writer| {
            let mut pos = 0;
            while let Some(rel) = search::memnstr(&hay[pos..], key) {
                writer.push(&hay[pos..pos + rel]);
                writer.push(val.as_bytes());
                pos += rel + key.len();
            }
            writer.push(&hay[pos..]);
        })));
    }
    let mut keys = transform::StrtrKeys::new();
    let mut int_buf = [0u8; php_runtime::string::LONG_MAX_LEN];
    for (key_ref, val_ref) in pairs {
        if !matches!(val_ref.kind(), Kind::Str(_)) {
            return None;
        }
        match key_ref.kind() {
            php_runtime::KeyRef::Str(ks) => {
                if ks.is_empty() {
                    return None;
                }
                keys.add(ks.as_bytes(), s.len());
            }
            php_runtime::KeyRef::Int(num) => {
                keys.add(
                    php_runtime::string::format_long(*num, &mut int_buf),
                    s.len(),
                );
            }
        }
    }
    let mut out = Out(ZStrBuilder::new());
    let mut alloc = s.len();
    let mut checked = s.len();
    let changed = transform::strtr_scan_into(
        s.as_bytes(),
        &keys,
        &mut out,
        |key| pairs.get_sym(key),
        |key, val_ref| {
            let Kind::Str(val) = val_ref.kind() else {
                return Err(());
            };
            alloc = alloc.saturating_sub(key.len()).saturating_add(val.len());
            if alloc > checked {
                if !fits(zstr_size(alloc - checked)) {
                    return Err(());
                }
                checked = alloc;
            }
            Ok(val.as_bytes())
        },
    )
    .ok()?;
    Some(Value::Str(if changed { out.0.finish() } else { s.clone() }))
}

/// `wordwrap()` (ref: `ext/standard/string.c`).
fn wordwrap(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    const NL: &[u8] = b"\n";
    let (text, width, brk, cut) = match *php_runtime::Kinds::of(args).as_slice() {
        [Kind::Str(t)] => (t, 75, NL, false),
        [Kind::Str(t), Kind::Int(w)] => (t, *w, NL, false),
        [Kind::Str(t), Kind::Int(w), Kind::Str(b)] => (t, *w, b.as_bytes(), false),
        [Kind::Str(t), Kind::Int(w), Kind::Str(b), Kind::Bool(c)] => (t, *w, b.as_bytes(), *c),
        _ => return None,
    };
    if text.is_empty() {
        return Some(Value::Str(ZStr::empty()));
    }
    if brk.is_empty() || (width == 0 && cut) {
        return None;
    }
    // The buffer `php_wordwrap()` allocates up front.
    let tl = text.len();
    let alloc = if brk.len() == 1 && !cut {
        tl
    } else if width > 0 {
        let chk = tl / usize::try_from(width).unwrap_or(usize::MAX) + 1;
        tl.saturating_add(chk.saturating_mul(brk.len()))
    } else {
        tl.saturating_mul(brk.len() + 1)
    };
    if !fits(zstr_size(alloc)) {
        return None;
    }
    // Short-circuit `text.len() <= width` (`width > 0`): C still returns a fresh
    // `zend_string` (`RETURN_NEW_STR`), so never clone `text` on shared inputs.
    if width > 0 && tl <= usize::try_from(width).unwrap_or(usize::MAX) {
        return Some(Value::Str(ZStr::new(text.as_bytes())));
    }
    if let ([b], false) = (brk, cut) {
        return Some(Value::Str(ZStr::from_slice_mapped(
            text.as_bytes(),
            |buf| {
                transform::wordwrap_single_break(buf, *b, width);
            },
        )));
    }
    let mut out = Out(ZStrBuilder::new());
    transform::wordwrap_into(text.as_bytes(), width, brk, cut, &mut out).ok()?;
    Some(Value::Str(out.0.finish()))
}

/// Allowed-tags buffer for direct `strip_tags()` without heap allocation for
/// string, null, or small array (`<= 256` formatted bytes) tag lists.
enum DirectAllowed<'a> {
    None,
    Borrowed(&'a [u8]),
    Stack([u8; 256], usize),
    Heap(Vec<u8>),
}

impl DirectAllowed<'_> {
    #[inline]
    fn as_deref(&self) -> Option<&[u8]> {
        match self {
            Self::None => None,
            Self::Borrowed(s) => Some(s),
            Self::Stack(buf, len) => Some(&buf[..*len]),
            Self::Heap(v) => Some(v.as_slice()),
        }
    }
}

/// Validates and formats `$allowed_tags` for direct `strip_tags()`, declining
/// (`None`) on any non-string array element, reference, or non-string/null/array
/// type so coercions/warnings/exceptions run in the framed handler.
fn parse_strip_tags_allowed(arg: Option<&Value>) -> Option<DirectAllowed<'_>> {
    let Some(v) = arg else {
        return Some(DirectAllowed::None);
    };
    match v.kind() {
        Kind::Undef | Kind::Null => Some(DirectAllowed::None),
        Kind::Str(s) => Some(DirectAllowed::Borrowed(s.as_bytes())),
        Kind::Array(list) => {
            if list.is_empty() {
                return Some(DirectAllowed::None);
            }
            let mut total = 0usize;
            for (_, elem) in list {
                let s = elem.as_str()?;
                total = total.checked_add(s.len())?.checked_add(2)?;
            }
            if total <= 256 {
                let mut buf = [0u8; 256];
                let mut pos = 0usize;
                for (_, elem) in list {
                    let sb = elem.as_str()?.as_bytes();
                    buf[pos] = b'<';
                    pos += 1;
                    buf[pos..pos + sb.len()].copy_from_slice(sb);
                    pos += sb.len();
                    buf[pos] = b'>';
                    pos += 1;
                }
                return Some(DirectAllowed::Stack(buf, pos));
            }
            if !fits(total) {
                return None;
            }
            let mut out = Vec::with_capacity(total);
            for (_, elem) in list {
                let sb = elem.as_str()?.as_bytes();
                out.push(b'<');
                out.extend_from_slice(sb);
                out.push(b'>');
            }
            Some(DirectAllowed::Heap(out))
        }
        _ => None,
    }
}

/// `strip_tags(string $string, array|string|null $allowed_tags = null)`
/// (ref: `ext/standard/string.c` `PHP_FUNCTION(strip_tags)`).
fn strip_tags(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    if args.is_empty() || args.len() > 2 {
        return None;
    }
    let s = args[0].as_str()?;
    let allowed = parse_strip_tags_allowed(args.get(1).copied())?;
    let s_bytes = s.as_bytes();
    if search::find_any_byte2(s_bytes, b'<', 0).is_none() {
        return Some(Value::Str(ZStr::new(s_bytes)));
    }
    if s_bytes.len() <= 512 {
        let mut stack = [0u8; 512];
        let n = strip_tags::strip_tags_into(s_bytes, allowed.as_deref(), &mut stack);
        return Some(Value::Str(ZStr::new(&stack[..n])));
    }
    if !fits(zstr_size(s_bytes.len())) {
        return None;
    }
    let mut out = Out(ZStrBuilder::new());
    transform::strip_tags_into_sink(s_bytes, allowed.as_deref(), &mut out);
    Some(Value::Str(out.0.finish()))
}

/// `substr_replace()` of a string or array of strings/ints (ref: `ext/standard/string.c`).
fn substr_replace(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    match *php_runtime::Kinds::of(args).as_slice() {
        [Kind::Str(s), Kind::Str(r), Kind::Int(f)] => {
            let bytes = s.as_bytes();
            let (start, cut) = search::substr_replace_range(bytes.len(), *f, None);
            Some(Value::Str(ZStr::concat3(
                &bytes[..start],
                r.as_bytes(),
                &bytes[start + cut..],
            )))
        }
        [Kind::Str(s), Kind::Str(r), Kind::Int(f), Kind::Int(l)] => {
            let bytes = s.as_bytes();
            let (start, cut) = search::substr_replace_range(bytes.len(), *f, Some(*l));
            Some(Value::Str(ZStr::concat3(
                &bytes[..start],
                r.as_bytes(),
                &bytes[start + cut..],
            )))
        }
        [Kind::Array(subjects), _, _] => substr_replace_array(subjects, args[1], args[2], None),
        [Kind::Array(subjects), _, _, _] => {
            substr_replace_array(subjects, args[1], args[2], Some(args[3]))
        }
        _ => None,
    }
}

/// Scalar `int`/`string` formatted into a stack buffer (no heap alloc for ints).
fn scalar_str_bytes<'a>(v: &'a Value, buf: &'a mut [u8; 24]) -> Option<&'a [u8]> {
    match v.kind() {
        Kind::Str(s) => Some(s.as_bytes()),
        Kind::Int(n) => Some(int_bytes(*n, buf)),
        _ => None,
    }
}

fn int_bytes(n: i64, buf: &mut [u8; 24]) -> &[u8] {
    let mut u = n.unsigned_abs();
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (u % 10) as u8;
        u /= 10;
        if u == 0 {
            break;
        }
    }
    if n < 0 {
        i -= 1;
        buf[i] = b'-';
    }
    &buf[i..]
}

fn substr_replace_array(
    subjects: &php_runtime::ZArray,
    repl: &Value,
    from: &Value,
    len: Option<&Value>,
) -> Option<Value> {
    let mut r_buf = [0u8; 24];
    let (mut repl_iter, repl_scalar) = match repl.kind() {
        Kind::Array(a) => (Some(a.values()), None),
        _ => (None, Some(scalar_str_bytes(repl, &mut r_buf)?)),
    };
    let (mut from_iter, from_scalar) = match from.kind() {
        Kind::Array(a) => (Some(a.values()), 0i64),
        Kind::Int(n) => (None, *n),
        _ => return None,
    };
    let (mut len_iter, len_scalar) = match len.map(Value::kind) {
        None | Some(Kind::Undef | Kind::Null) => (None, None),
        Some(Kind::Array(a)) => (Some(a.values()), None),
        Some(Kind::Int(n)) => (None, Some(*n)),
        Some(_) => return None,
    };
    let mut out = if subjects.table().is_packed() {
        php_runtime::HashTable::with_capacity_packed(subjects.len())
    } else {
        php_runtime::HashTable::with_capacity(subjects.len())
    };
    let mut s_buf = [0u8; 24];
    let mut r_elem_buf = [0u8; 24];
    for (k, v) in subjects {
        let sb = scalar_str_bytes(v, &mut s_buf)?;
        let f = match &mut from_iter {
            Some(it) => match it.next().map(Value::kind) {
                Some(Kind::Int(n)) => *n,
                Some(_) => return None,
                None => 0,
            },
            None => from_scalar,
        };
        let l = match &mut len_iter {
            Some(it) => match it.next().map(Value::kind) {
                Some(Kind::Int(n)) => Some(*n),
                Some(_) => return None,
                None => None,
            },
            None => len_scalar,
        };
        let rb = match &mut repl_iter {
            Some(it) => match it.next() {
                Some(x) => scalar_str_bytes(x, &mut r_elem_buf)?,
                None => &[],
            },
            None => repl_scalar.unwrap_or(&[]),
        };
        let (start, cut) = search::substr_replace_range(sb.len(), f, l);
        let piece = ZStr::concat3(&sb[..start], rb, &sb[start + cut..]);
        out.insert(k.clone(), Value::Str(piece));
    }
    Some(Value::Array(php_runtime::ZArray::from_table(out)))
}

/// `implode()` and `join()` of an array of strings and integers (ref:
/// `ext/standard/string.c` `php_implode`).
/// Direct `implode($glue, $pieces)` / `join($glue, $pieces)` without `Kinds::of`.
pub(crate) fn implode_direct(glue: &ZStr, pieces: &ZArray) -> Option<Value> {
    let r = implode_join_parts(glue, pieces)?;
    crate::gc::implode_released(pieces);
    Some(r)
}

pub(crate) fn implode(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let empty = ZStr::empty();
    let (glue, pieces) = match *php_runtime::Kinds::of(args).as_slice() {
        [Kind::Array(p)] => (&empty, p),
        [Kind::Str(g), Kind::Array(p)] => (g, p),
        _ => return None,
    };
    implode_direct(glue, pieces)
}

/// [`implode`]'s join.
fn implode_join_parts(glue: &ZStr, pieces: &ZArray) -> Option<Value> {
    let count = pieces.len();
    if count == 0 {
        return Some(Value::Str(ZStr::empty()));
    }
    // Single-pass stack fast path for small packed string arrays (e.g. `join(',', $a)`):
    // avoids double iteration, stack zero-init, and `ZStr::join_exact` closure overhead.
    if pieces.is_packed() && pieces.is_without_holes() && count <= 32 {
        let gb = glue.as_bytes();
        let mut buf = [std::mem::MaybeUninit::<u8>::uninit(); 256];
        let mut pos = 0usize;
        let mut valid = count == 1 || glue.is_valid_utf8();
        let mut fits_stack = true;
        for (i, v) in pieces.values().enumerate() {
            let Kind::Str(s) = v.kind() else {
                fits_stack = false;
                break;
            };
            if count == 1 {
                return Some(Value::Str(s.clone()));
            }
            let sb = s.as_bytes();
            let add = if i > 0 { gb.len() + sb.len() } else { sb.len() };
            if pos + add > 256 {
                fits_stack = false;
                break;
            }
            // SAFETY: `pos + add <= 256` checked right above.
            unsafe {
                let dst = buf.as_mut_ptr().cast::<u8>();
                if i > 0 && !gb.is_empty() {
                    std::ptr::copy_nonoverlapping(gb.as_ptr(), dst.add(pos), gb.len());
                    pos += gb.len();
                }
                if !sb.is_empty() {
                    std::ptr::copy_nonoverlapping(sb.as_ptr(), dst.add(pos), sb.len());
                    pos += sb.len();
                }
            }
            valid &= s.is_valid_utf8();
        }
        if fits_stack {
            // SAFETY: `buf[..pos]` was initialized above.
            let slice = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), pos) };
            let out = ZStr::init_fast(slice);
            if valid && !out.is_valid_utf8() {
                out.mark_valid_utf8();
            }
            return Some(Value::Str(out));
        }
    }
    let mut known = 0usize;
    let mut all_str = true;
    let mut valid = count == 1 || glue.is_valid_utf8();
    for v in pieces.values() {
        match v.kind() {
            Kind::Str(s) => {
                if count == 1 {
                    return Some(Value::Str(s.clone()));
                }
                known = known.saturating_add(s.len());
                valid &= s.is_valid_utf8();
            }
            Kind::Int(n) => {
                all_str = false;
                known = known.saturating_add(long_str_len(*n));
            }
            _ => return None,
        }
    }
    let total = known.saturating_add(glue.len().saturating_mul(count - 1));
    if !fits(zstr_size(total)) {
        return None;
    }
    if all_str {
        let strs = pieces.values().map(|v| match v.kind() {
            Kind::Str(s) => s.as_bytes(),
            _ => &[],
        });
        return Some(Value::Str(ZStr::join_exact(
            glue.as_bytes(),
            total,
            valid,
            strs,
        )));
    }
    let mut out = ZStrBuilder::with_capacity(total);
    for (i, v) in pieces.values().enumerate() {
        if i > 0 {
            out.push_bytes(glue.as_bytes());
        }
        match v.kind() {
            Kind::Str(s) => out.push_bytes(s.as_bytes()),
            Kind::Int(n) => out.push_long(*n),
            _ => {}
        }
    }
    let out = out.finish();
    if valid && !out.is_valid_utf8() {
        out.mark_valid_utf8();
    }
    Some(Value::Str(out))
}

/// The non-overlapping occurrences of the non-empty `needle` in `hay`.
fn occurrences(hay: &[u8], needle: &[u8]) -> usize {
    if needle.len() > hay.len() {
        return 0;
    }
    if let [b] = needle {
        #[allow(clippy::naive_bytecount)]
        return hay.iter().filter(|&&c| c == *b).count();
    }
    let mut count = 0;
    let mut p = 0;
    while let Some(r) = search::memnstr(&hay[p..], needle) {
        count += 1;
        p += r + needle.len();
    }
    count
}

/// `explode()` with a non-empty separator (ref: `ext/standard/string.c`
/// `php_explode`).
pub(crate) fn explode(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let (sep, s, limit) = match *php_runtime::Kinds::of(args).as_slice() {
        [Kind::Str(sep), Kind::Str(s)] => (sep, s, i64::MAX),
        [Kind::Str(sep), Kind::Str(s), Kind::Int(l)] => (sep, s, *l),
        _ => return None,
    };
    if sep.is_empty() {
        return None;
    }
    let (sb, hay) = (sep.as_bytes(), s.as_bytes());
    // Fast single-pass path for `explode($sep, $s)` and a positive limit
    // (`php_explode`'s loop: at most `limit - 1` splits, then the rest):
    // avoids scanning `hay` twice (once for `occurrences` and once for
    // `split_all`).
    if limit > 1 && hay.len() <= 4096 {
        let max_splits = usize::try_from(limit - 1).unwrap_or(usize::MAX);
        let mut splits = 0usize;
        // Conservative upper bound: at most `hay.len() + 1` empty elements.
        let max_pieces = hay.len() + 1;
        if fits(
            max_pieces
                .saturating_mul(ELEM_EMPTY)
                .saturating_add(hay.len()),
        ) {
            let mut out = php_runtime::HashTable::with_capacity_packed(8);
            if sb.len() == 1 {
                let needle = sb[0];
                let mut start = 0usize;
                // A short string a byte at a time; a longer one by
                // `memchr` from separator to separator, a long piece
                // skipped at its speed.
                let short = hay.len() <= 16;
                while splits < max_splits {
                    let found = if short {
                        hay[start..].iter().position(|&c| c == needle)
                    } else {
                        search::find_byte(&hay[start..], needle)
                    };
                    let Some(at) = found else {
                        break;
                    };
                    let i = start + at;
                    let _ = out.push(Value::Str(ZStr::init_fast(&hay[start..i])));
                    start = i + 1;
                    splits += 1;
                }
                if start == 0 {
                    // No separator found: share the original string handle (`ZVAL_STR_COPY`).
                    let _ = out.push(Value::Str(s.clone()));
                } else {
                    let _ = out.push(Value::Str(ZStr::init_fast(&hay[start..])));
                }
            } else {
                let mut start = 0usize;
                while splits < max_splits {
                    let Some(at) = search::memnstr(&hay[start..], sb) else {
                        break;
                    };
                    let _ = out.push(Value::Str(ZStr::init_fast(&hay[start..start + at])));
                    start += at + sb.len();
                    splits += 1;
                }
                if start == 0 {
                    let _ = out.push(Value::Str(s.clone()));
                } else {
                    let _ = out.push(Value::Str(ZStr::init_fast(&hay[start..])));
                }
            }
            return Some(Value::Array(ZArray::from_table(out)));
        }
    }
    // (A positive limit: no more of them than are asked for.)
    let pieces = if limit > 1 {
        let wanted = usize::try_from(limit).unwrap_or(usize::MAX);
        let (mut n, mut pos) = (1, 0);
        while n <= wanted {
            let Some(at) = search::memnstr(&hay[pos..], sb) else {
                break;
            };
            pos += at + sb.len();
            n += 1;
        }
        n
    } else {
        occurrences(hay, sb) + 1
    };
    if !fits(pieces.saturating_mul(ELEM_EMPTY).saturating_add(hay.len())) {
        return None;
    }
    // Every piece kept: the list built to size, with no vector of the pieces.
    if pieces > 1 && i64::try_from(pieces).is_ok_and(|p| limit >= p) {
        return Some(Value::Array(ZArray::from_list_sized(
            pieces,
            search::split_all(sb, hay).map(|p| Value::Str(ZStr::init_fast(p))),
        )));
    }
    // No separator in the string (a limit of 0 counts as 1): the string
    // itself, its handle shared, as `php_explode`'s `ZVAL_STR_COPY`.
    if pieces == 1 && limit >= 0 {
        return Some(Value::Array(ZArray::from_list_sized(
            1,
            std::iter::once(Value::Str(s.clone())),
        )));
    }
    // A positive limit below the number of pieces: `limit - 1` pieces and
    // the unsplit rest, built to size.
    if limit > 1 {
        let count = usize::try_from(limit).ok()?;
        let (mut pos, mut taken) = (0, 0);
        let parts = std::iter::from_fn(move || {
            taken += 1;
            if taken > count {
                return None;
            }
            if taken == count {
                return Some(&hay[pos..]);
            }
            let at = search::memnstr(&hay[pos..], sb)?;
            let piece = &hay[pos..pos + at];
            pos += at + sb.len();
            Some(piece)
        });
        return Some(Value::Array(ZArray::from_list_sized(
            count,
            parts.map(|p| Value::Str(ZStr::init_fast(p))),
        )));
    }
    let parts = search::explode_slices(sb, hay, limit).ok()?;
    Some(Value::Array(ZArray::from_values(parts.into_iter().map(
        |p| {
            Value::Str(if p.len() == hay.len() {
                s.clone()
            } else {
                ZStr::init_fast(p)
            })
        },
    ))))
}

/// `mt_getrandmax()`, `getrandmax()`.
fn getrandmax(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    args.is_empty().then_some(Value::Int(2_147_483_647))
}

// ---------------------------------------------------------------------
// Mutable-slot (`rc == 1` in-place) direct string builtins
// ---------------------------------------------------------------------

fn strrev_mut(_vm: &Vm, args: &mut [Value]) -> Option<Value> {
    let [a0] = args else {
        return None;
    };
    if !a0.is_string() {
        return None;
    }
    if let Some(mut s) = steal_unique_str(a0) {
        s.make_mut().reverse();
        return Some(Value::Str(s));
    }
    let src = a0.as_str()?.as_bytes();
    Some(Value::Str(ZStr::build(src.len(), |out| {
        for (o, &c) in out.iter_mut().zip(src.iter().rev()) {
            *o = c;
        }
    })))
}

fn str_rot13_mut(_vm: &Vm, args: &mut [Value]) -> Option<Value> {
    let [a0] = args else {
        return None;
    };
    if !a0.is_string() {
        return None;
    }
    if let Some(mut s) = steal_unique_str(a0) {
        let valid = s.is_valid_utf8();
        transform::str_rot13_in_place(s.make_mut());
        if valid && !s.is_valid_utf8() {
            s.mark_valid_utf8();
        }
        return Some(Value::Str(s));
    }
    let s = a0.as_str()?;
    let valid = s.is_valid_utf8();
    let out = ZStr::from_slice_mapped(s.as_bytes(), transform::str_rot13_in_place);
    if valid && !out.is_valid_utf8() {
        out.mark_valid_utf8();
    }
    Some(Value::Str(out))
}

fn url_encode_mut(args: &mut [Value], raw: bool) -> Option<Value> {
    let [a0] = args else {
        return None;
    };
    let s = a0.as_str()?;
    let src = s.as_bytes();
    if src.len() <= 32 {
        let mut buf = [0u8; 96];
        return Some(
            match php_stdstr::url::url_encode_one_pass(src, raw, &mut buf) {
                None => Value::Str(
                    steal_unique_str(a0)
                        .unwrap_or_else(|| ZStr::new(a0.as_str().map_or(&[][..], ZStr::as_bytes))),
                ),
                Some(n) => Value::Str(ZStr::from(&buf[..n])),
            },
        );
    }
    match php_stdstr::url::url_encoded_len(src, raw) {
        None => Some(Value::Str(steal_unique_str(a0).unwrap_or_else(|| {
            ZStr::new(a0.as_str().map_or(&[][..], ZStr::as_bytes))
        }))),
        Some(len) => Some(Value::Str(ZStr::build(len, |out| {
            php_stdstr::url::url_encode_to_slice(src, raw, out);
        }))),
    }
}

fn urlencode_mut(_vm: &Vm, args: &mut [Value]) -> Option<Value> {
    url_encode_mut(args, false)
}

fn rawurlencode_mut(_vm: &Vm, args: &mut [Value]) -> Option<Value> {
    url_encode_mut(args, true)
}

fn stripslashes_mut(_vm: &Vm, args: &mut [Value]) -> Option<Value> {
    let [a0] = args else {
        return None;
    };
    let Some(first) = search::find_byte(a0.as_str()?.as_bytes(), b'\\') else {
        return Some(Value::Str(steal_unique_str(a0).unwrap_or_else(|| {
            ZStr::new(a0.as_str().map_or(&[][..], ZStr::as_bytes))
        })));
    };
    if let Some(mut owned) = steal_unique_str(a0) {
        let new_len = php_stdstr::slashes::stripslashes_in_place_from(owned.make_mut(), first);
        owned.shrink_in_place(new_len);
        return Some(Value::Str(owned));
    }
    let mut out = Out(ZStrBuilder::new());
    php_stdstr::slashes::stripslashes_into(a0.as_str()?.as_bytes(), &mut out);
    Some(Value::Str(out.0.finish()))
}

fn stripcslashes_mut(_vm: &Vm, args: &mut [Value]) -> Option<Value> {
    let [a0] = args else {
        return None;
    };
    let Some(first) = search::find_byte(a0.as_str()?.as_bytes(), b'\\') else {
        return Some(Value::Str(steal_unique_str(a0).unwrap_or_else(|| {
            ZStr::new(a0.as_str().map_or(&[][..], ZStr::as_bytes))
        })));
    };
    if let Some(mut owned) = steal_unique_str(a0) {
        let new_len = php_stdstr::slashes::stripcslashes_in_place_from(owned.make_mut(), first);
        owned.shrink_in_place(new_len);
        return Some(Value::Str(owned));
    }
    let mut out = Out(ZStrBuilder::new());
    php_stdstr::slashes::stripcslashes_into(a0.as_str()?.as_bytes(), &mut out);
    Some(Value::Str(out.0.finish()))
}

fn quoted_printable_decode_mut(_vm: &Vm, args: &mut [Value]) -> Option<Value> {
    let [a0] = args else {
        return None;
    };
    let (empty, first) = {
        let src = a0.as_str()?.as_bytes();
        (src.is_empty(), search::find_byte(src, b'='))
    };
    if empty {
        return Some(Value::Str(ZStr::empty()));
    }
    let Some(first) = first else {
        return Some(Value::Str(steal_unique_str(a0).unwrap_or_else(|| {
            ZStr::new(a0.as_str().map_or(&[][..], ZStr::as_bytes))
        })));
    };
    if let Some(mut owned) = steal_unique_str(a0) {
        let new_len = php_stdstr::quoted_printable::quoted_printable_decode_in_place_from(
            owned.make_mut(),
            first,
        );
        owned.shrink_in_place(new_len);
        return Some(Value::Str(owned));
    }
    let mut out = Out(ZStrBuilder::new());
    php_stdstr::quoted_printable::quoted_printable_decode_into(a0.as_str()?.as_bytes(), &mut out);
    Some(Value::Str(out.0.finish()))
}

fn ucwords_mut(_vm: &Vm, args: &mut [Value]) -> Option<Value> {
    let custom = match args {
        [a0] if a0.is_string() => None,
        [a0, a1] if a0.is_string() && a1.is_string() => Some(a1.as_str()?),
        _ => return None,
    };
    let mask_owned;
    let mask = if let Some(delims) = custom {
        let mut n = Notices::new();
        mask_owned = transform::ucwords_mask(delims.as_bytes(), &mut n);
        if !n.is_empty() {
            return None;
        }
        &mask_owned
    } else {
        &transform::UCWORDS_DEFAULT_MASK
    };
    if args[0].as_str()?.is_empty() {
        return Some(Value::Str(ZStr::empty()));
    }
    if let Some(mut s) = steal_unique_str(&mut args[0]) {
        let valid = s.is_valid_utf8();
        transform::ucwords_in_place(s.make_mut(), mask);
        if valid && !s.is_valid_utf8() {
            s.mark_valid_utf8();
        }
        return Some(Value::Str(s));
    }
    let s = args[0].as_str()?;
    let valid = s.is_valid_utf8();
    let out = ZStr::from_slice_mapped(s.as_bytes(), |b| {
        transform::ucwords_in_place(b, mask);
    });
    if valid && !out.is_valid_utf8() {
        out.mark_valid_utf8();
    }
    Some(Value::Str(out))
}

fn addcslashes_mut(_vm: &Vm, args: &mut [Value]) -> Option<Value> {
    let [a0, a1] = args else {
        return None;
    };
    let (s, chars) = (a0.as_str()?, a1.as_str()?);
    let list = chars.as_bytes();
    if search::find_byte(list, b'.').is_some() {
        return None;
    }
    if s.is_empty() {
        return Some(Value::Str(ZStr::empty()));
    }
    if list.is_empty() {
        return Some(Value::Str(steal_unique_str(a0).unwrap_or_else(|| {
            a0.as_str().map_or_else(ZStr::empty, ZStr::clone)
        })));
    }
    let mut notices = Notices::new();
    let mask = analysis::charmask(list, "addcslashes", &mut notices);
    let src = s.as_bytes();
    match php_stdstr::slashes::addcslashes_len(src, &mask) {
        Some(len) => Some(Value::Str(ZStr::build(len, |dst| {
            php_stdstr::slashes::addcslashes_to_slice(src, &mask, dst);
        }))),
        None => Some(Value::Str(steal_unique_str(a0).unwrap_or_else(|| {
            ZStr::new(a0.as_str().map_or(&[][..], ZStr::as_bytes))
        }))),
    }
}

fn basename_mut(_vm: &Vm, args: &mut [Value]) -> Option<Value> {
    let (start, len) = {
        let (p, suffix): (&ZStr, &[u8]) = match &*args {
            [a0] if a0.is_string() => (a0.as_str()?, &[][..]),
            [a0, a1] if a0.is_string() && a1.is_string() => (a0.as_str()?, a1.as_str()?.as_bytes()),
            _ => return None,
        };
        let pb = p.as_bytes();
        let slice = transform::basename_slice(pb, suffix);
        if slice.is_empty() {
            (0, 0)
        } else {
            (slice.as_ptr() as usize - pb.as_ptr() as usize, slice.len())
        }
    };
    if len == 0 {
        return Some(Value::Str(ZStr::empty()));
    }
    if start == 0 {
        if let Some(mut s) = steal_unique_str(&mut args[0]) {
            s.shrink_in_place(len);
            return Some(Value::Str(s));
        }
    }
    let pb = args[0].as_str()?.as_bytes();
    Some(Value::Str(ZStr::from(&pb[start..start + len])))
}

pub(super) fn trim_args_mut(args: &mut [Value], mode: TrimMode) -> Option<Value> {
    let has_custom = match args {
        [a0] if a0.is_string() => false,
        [a0, a1] if a0.is_string() && a1.is_string() => true,
        _ => return None,
    };
    let (s_len, start, new_len) = {
        let s = args[0].as_str()?;
        let sb = s.as_bytes();
        let r = if has_custom {
            let w = args[1].as_str()?;
            let mut n = Notices::new();
            let r = transform::trim(sb, Some(w.as_bytes()), mode, &mut n);
            if !n.is_empty() {
                return None;
            }
            r
        } else {
            transform::trim_default(sb, mode)
        };
        let start = if r.is_empty() {
            0
        } else {
            r.as_ptr() as usize - sb.as_ptr() as usize
        };
        (sb.len(), start, r.len())
    };
    if new_len == s_len {
        return Some(Value::Str(steal_unique_str(&mut args[0]).unwrap_or_else(
            || args[0].as_str().map_or_else(ZStr::empty, ZStr::clone),
        )));
    }
    if new_len == 0 {
        return Some(Value::Str(ZStr::empty()));
    }
    if start == 0 {
        if let Some(mut s) = steal_unique_str(&mut args[0]) {
            let valid = !has_custom && s.is_valid_utf8();
            s.shrink_in_place(new_len);
            if valid && !s.is_valid_utf8() {
                s.mark_valid_utf8();
            }
            return Some(Value::Str(s));
        }
    }
    let sb = args[0].as_str()?.as_bytes();
    Some(Value::Str(ZStr::from(&sb[start..start + new_len])))
}

fn chop_mut(_vm: &Vm, args: &mut [Value]) -> Option<Value> {
    trim_args_mut(args, TrimMode::Right)
}

fn str_ireplace_mut(_vm: &Vm, args: &mut [Value]) -> Option<Value> {
    super::extra::replace_values_mut(args, true)
}

/// Mutable-slot `html_entity_decode(string $string, int $flags = ...,
/// ?string $encoding = null)` (ref: `ext/standard/html.c`
/// `php_unescape_html_entities()`).
///
/// Observability invariants:
/// - All argument validation and charset resolution happen before stealing
///   `args[0]`, so declining (`None`) leaves every slot untouched.
/// - When no `&` occurs, returns the input itself before charset lookup
///   (stealing `rc == 1` or cloning `rc >= 2`, matching `zend_string_copy` at
///   `html.c:1071`).
/// - When `&` occurs and `args[0]` is uniquely held (`is_unique_counted()`,
///   `rc == 1`), decodes in place whenever every entity satisfies
///   `write_pos + decoded_len <= next_read_pos` and shrinks via
///   `shrink_in_place()`. If an expanding HTML5 two-codepoint entity (such as
///   `&nLt;` / `&nGt;`, 5 -> 6 UTF-8 bytes) collides with unread input,
///   cleanly spills the decoded prefix + entity + remainder into a fresh
///   `ZStrBuilder`. Cached hash and `F_LOWER` are invalidated; `F_VALID_UTF8`
///   is preserved only when `charset == Charset::Utf8` and the input was valid
///   UTF-8.
/// - Shared/interned/inline strings with `&` write into a fresh `ZStrBuilder`,
///   preserving `debug_zval_dump()` refcounts.
fn html_entity_decode_mut(vm: &Vm, args: &mut [Value]) -> Option<Value> {
    let (flags, explicit_cs) = match &*args {
        [a0] if a0.is_string() => (html::DEFAULT_FLAGS, None),
        [a0, a1] if a0.is_string() => (a1.as_int()?, None),
        [a0, a1, a2] if a0.is_string() => (a1.as_int()?, parse_html_encoding(a2)?),
        _ => return None,
    };
    let Some(first) = search::find_byte(args[0].as_str()?.as_bytes(), b'&') else {
        return Some(Value::Str(steal_unique_str(&mut args[0]).unwrap_or_else(
            || args[0].as_str().map_or_else(ZStr::empty, ZStr::clone),
        )));
    };
    let cs = explicit_cs.or_else(|| default_charset(vm))?;
    warm_tables();
    if let Some(mut owned) = steal_unique_str(&mut args[0]) {
        let valid_utf8 = cs == html::Charset::Utf8 && owned.is_valid_utf8();
        let mut spill = Out(ZStrBuilder::new());
        if let Some(new_len) = html::html_entity_decode_in_place_or_into(
            owned.make_mut(),
            first,
            flags,
            cs,
            &mut spill,
        ) {
            owned.shrink_in_place(new_len);
            if valid_utf8 && !owned.is_valid_utf8() {
                owned.mark_valid_utf8();
            }
            return Some(Value::Str(owned));
        }
        let res = spill.0.finish();
        if valid_utf8 && !res.is_valid_utf8() {
            res.mark_valid_utf8();
        }
        return Some(Value::Str(res));
    }
    let s = args[0].as_str()?;
    let valid_utf8 = cs == html::Charset::Utf8 && s.is_valid_utf8();
    let mut out = Out(ZStrBuilder::new());
    html::html_entity_decode_from_into(s.as_bytes(), first, flags, cs, &mut out);
    let res = out.0.finish();
    if valid_utf8 && !res.is_valid_utf8() {
        res.mark_valid_utf8();
    }
    Some(Value::Str(res))
}

/// Mutable-slot `strtr()` (ref: `ext/standard/string.c` `PHP_FUNCTION(strtr)`).
///
/// # Observability invariants
/// - Declines (`None`) before touching any slot on non-string/non-array shapes,
///   empty array keys (which emit `E_WARNING`), non-string pair values (which
///   coerce/warn/throw), or results exceeding `memory_limit`.
/// - Empty `$string` returns `ZStr::empty()` (`RETURN_EMPTY_STRING()`).
/// - 3-arg `strtr($s, $from, $to)`:
///   - Mutates uniquely held (`rc == 1`) subjects directly in place via
///     `make_mut()` (0 allocs; cached hash and `F_LOWER` cleared; `F_VALID_UTF8`
///     preserved only when all effective byte changes are ASCII-to-ASCII).
///   - On unchanged inputs, steals `rc == 1` or returns `s.clone()` (matching
///     C's `zend_string_copy`), except `n == 1 && from[0] == to[0]` when
///     `from[0]` occurs in a shared `rc >= 2` string (where C allocates a fresh
///     string, observable via `debug_zval_dump()`).
///   - Shared `rc >= 2` inputs stream directly into `ZStr::fill_exact` (zero
///     intermediate `Vec<u8>`).
/// - 2-arg `strtr($s, $pairs)`:
///   - Single-pair non-growing replacements on `rc == 1` mutate in place via
///     `replace_one_owned`; multi-pair replacements stream directly into
///     `ZStrBuilder` via `strtr_scan_into` (zero `Vec<u8>`), stealing `rc == 1`
///     or cloning `rc >= 2` when nothing matches.
#[allow(clippy::too_many_lines)]
fn strtr_mut(_vm: &Vm, args: &mut [Value]) -> Option<Value> {
    match args {
        [a0, a1, a2] if a0.is_string() && a1.is_string() && a2.is_string() => {
            if a0.as_str()?.is_empty() {
                return Some(Value::Str(ZStr::empty()));
            }
            let from_b = a1.as_str()?.as_bytes();
            let to_b = a2.as_str()?.as_bytes();
            let min_len = from_b.len().min(to_b.len());
            if min_len == 0 {
                return Some(Value::Str(steal_unique_str(a0).unwrap_or_else(|| {
                    a0.as_str().map_or_else(ZStr::empty, ZStr::clone)
                })));
            }
            if min_len == 1 {
                let (from_byte, to_byte) = (from_b[0], to_b[0]);
                let Some(first) = search::find_byte(a0.as_str()?.as_bytes(), from_byte) else {
                    return Some(Value::Str(steal_unique_str(a0).unwrap_or_else(|| {
                        a0.as_str().map_or_else(ZStr::empty, ZStr::clone)
                    })));
                };
                if from_byte == to_byte {
                    return Some(Value::Str(steal_unique_str(a0).unwrap_or_else(|| {
                        ZStr::new(a0.as_str().map_or(&[][..], ZStr::as_bytes))
                    })));
                }
                if let Some(mut owned) = steal_unique_str(a0) {
                    let preserve_utf8 = owned.is_valid_utf8() && from_byte < 0x80 && to_byte < 0x80;
                    for byte in &mut owned.make_mut()[first..] {
                        if *byte == from_byte {
                            *byte = to_byte;
                        }
                    }
                    if preserve_utf8 && !owned.is_valid_utf8() {
                        owned.mark_valid_utf8();
                    }
                    return Some(Value::Str(owned));
                }
                let subj = a0.as_str()?;
                let src = subj.as_bytes();
                let preserve_utf8 = subj.is_valid_utf8() && from_byte < 0x80 && to_byte < 0x80;
                return Some(Value::Str(ZStr::fill_exact(
                    src.len(),
                    preserve_utf8,
                    |writer| {
                        writer.push(&src[..first]);
                        for &byte in &src[first..] {
                            writer.push_byte(if byte == from_byte { to_byte } else { byte });
                        }
                    },
                )));
            }
            let (xlat, ascii_ok) = transform::strtr_build_table(from_b, to_b);
            let Some(first) = transform::strtr_first_change(a0.as_str()?.as_bytes(), &xlat) else {
                return Some(Value::Str(steal_unique_str(a0).unwrap_or_else(|| {
                    a0.as_str().map_or_else(ZStr::empty, ZStr::clone)
                })));
            };
            if let Some(mut owned) = steal_unique_str(a0) {
                let preserve_utf8 = owned.is_valid_utf8() && ascii_ok;
                transform::strtr_table_in_place_from(owned.make_mut(), first, &xlat);
                if preserve_utf8 && !owned.is_valid_utf8() {
                    owned.mark_valid_utf8();
                }
                return Some(Value::Str(owned));
            }
            let subj = a0.as_str()?;
            let src = subj.as_bytes();
            let preserve_utf8 = subj.is_valid_utf8() && ascii_ok;
            Some(Value::Str(ZStr::fill_exact(
                src.len(),
                preserve_utf8,
                |writer| {
                    let mut out = FillOut(writer);
                    transform::strtr_table_from_into(src, first, &xlat, &mut out);
                },
            )))
        }
        [a0, a1] if a0.is_string() && a1.is_array() => {
            if a0.as_str()?.is_empty() {
                return Some(Value::Str(ZStr::empty()));
            }
            let pairs = a1.as_array()?;
            if pairs.is_empty() {
                return Some(Value::Str(steal_unique_str(a0).unwrap_or_else(|| {
                    a0.as_str().map_or_else(ZStr::empty, ZStr::clone)
                })));
            }
            if pairs.len() == 1 {
                let (key_ref, val_ref) = pairs.iter().next()?;
                let Kind::Str(val) = val_ref.kind() else {
                    return None;
                };
                let mut int_buf = [0u8; php_runtime::string::LONG_MAX_LEN];
                let key: &[u8] = match key_ref.kind() {
                    php_runtime::KeyRef::Str(ks) => {
                        if ks.is_empty() {
                            return None;
                        }
                        ks.as_bytes()
                    }
                    php_runtime::KeyRef::Int(num) => {
                        php_runtime::string::format_long(*num, &mut int_buf)
                    }
                };
                if val.len() <= key.len() {
                    if let Some(owned) = steal_unique_str(a0) {
                        return match super::extra::replace_one_owned(
                            owned,
                            key,
                            val.as_bytes(),
                            false,
                        ) {
                            Ok(res) => Some(Value::Str(res)),
                            Err(orig) => {
                                *a0 = Value::Str(orig);
                                None
                            }
                        };
                    }
                }
                return strtr_pairs(a0.as_str()?, pairs);
            }
            let mut keys = transform::StrtrKeys::new();
            let mut int_buf = [0u8; php_runtime::string::LONG_MAX_LEN];
            let s_len = a0.as_str()?.len();
            for (key_ref, val_ref) in pairs {
                if !matches!(val_ref.kind(), Kind::Str(_)) {
                    return None;
                }
                match key_ref.kind() {
                    php_runtime::KeyRef::Str(ks) => {
                        if ks.is_empty() {
                            return None;
                        }
                        keys.add(ks.as_bytes(), s_len);
                    }
                    php_runtime::KeyRef::Int(num) => {
                        keys.add(php_runtime::string::format_long(*num, &mut int_buf), s_len);
                    }
                }
            }
            let mut out = Out(ZStrBuilder::new());
            let mut alloc = s_len;
            let mut checked = s_len;
            let changed = transform::strtr_scan_into(
                a0.as_str()?.as_bytes(),
                &keys,
                &mut out,
                |key| pairs.get_sym(key),
                |key, val_ref| {
                    let Kind::Str(val) = val_ref.kind() else {
                        return Err(());
                    };
                    alloc = alloc.saturating_sub(key.len()).saturating_add(val.len());
                    if alloc > checked {
                        if !fits(zstr_size(alloc - checked)) {
                            return Err(());
                        }
                        checked = alloc;
                    }
                    Ok(val.as_bytes())
                },
            )
            .ok()?;
            if changed {
                Some(Value::Str(out.0.finish()))
            } else {
                Some(Value::Str(steal_unique_str(a0).unwrap_or_else(|| {
                    a0.as_str().map_or_else(ZStr::empty, ZStr::clone)
                })))
            }
        }
        _ => None,
    }
}

/// Mutable-slot `wordwrap()` (ref: `ext/standard/string.c`
/// `PHP_FUNCTION(wordwrap)`).
///
/// # Observability invariants
/// - Declines (`None`) before modifying any slot on wrong arity/types, empty
///   `$break`, `width == 0 && cut`, or when C's upfront buffer estimate would
///   exceed `memory_limit`.
/// - Empty `$string` returns `ZStr::empty()` (`RETURN_EMPTY_STRING()`).
/// - C always returns a fresh `zend_string` (`RETURN_NEW_STR`) on non-empty
///   inputs, so shared (`rc >= 2`), interned, and inline strings NEVER return
///   `s.clone()`; only uniquely held (`rc == 1`) temporaries are stolen or
///   mutated in place (preserving `rc == 1`, invisible even to
///   `debug_zval_dump()`).
/// - Short-circuits `width > 0 && text.len() <= width` (steal on `rc == 1`,
///   `ZStr::new` on `rc >= 2`).
/// - Single-byte `!cut` mutates `rc == 1` in place via `make_mut()` +
///   `wordwrap_single_break()` (clearing cached hash and `F_LOWER`; preserving
///   `F_VALID_UTF8` only when `b < 0x80`).
/// - Multi-byte / `cut` streams directly into `ZStrBuilder` via
///   `wordwrap_into()` (zero intermediate `Vec<u8>`).
fn wordwrap_mut(_vm: &Vm, args: &mut [Value]) -> Option<Value> {
    const NL: &[u8] = b"\n";
    let (first_arg, rest) = args.split_first_mut()?;
    if !first_arg.is_string() {
        return None;
    }
    let (width, brk, cut) = match &*rest {
        [] => (75i64, NL, false),
        [a1] => (a1.as_int()?, NL, false),
        [a1, a2] => (a1.as_int()?, a2.as_str()?.as_bytes(), false),
        [a1, a2, a3] => (a1.as_int()?, a2.as_str()?.as_bytes(), a3.as_bool()?),
        _ => return None,
    };
    let tl = first_arg.as_str()?.len();
    if tl == 0 {
        return Some(Value::Str(ZStr::empty()));
    }
    if brk.is_empty() || (width == 0 && cut) {
        return None;
    }
    let alloc = if brk.len() == 1 && !cut {
        tl
    } else if width > 0 {
        let chk = tl / usize::try_from(width).unwrap_or(usize::MAX) + 1;
        tl.saturating_add(chk.saturating_mul(brk.len()))
    } else {
        tl.saturating_mul(brk.len() + 1)
    };
    if !fits(zstr_size(alloc)) {
        return None;
    }
    if width > 0 && tl <= usize::try_from(width).unwrap_or(usize::MAX) {
        return Some(Value::Str(steal_unique_str(first_arg).unwrap_or_else(
            || ZStr::new(first_arg.as_str().map_or(&[][..], ZStr::as_bytes)),
        )));
    }
    if let ([b], false) = (brk, cut) {
        if let Some(mut owned) = steal_unique_str(first_arg) {
            let preserve_utf8 = owned.is_valid_utf8() && *b < 0x80;
            transform::wordwrap_single_break(owned.make_mut(), *b, width);
            if preserve_utf8 && !owned.is_valid_utf8() {
                owned.mark_valid_utf8();
            }
            return Some(Value::Str(owned));
        }
        return Some(Value::Str(ZStr::from_slice_mapped(
            first_arg.as_str()?.as_bytes(),
            |buf| {
                transform::wordwrap_single_break(buf, *b, width);
            },
        )));
    }
    let mut out = Out(ZStrBuilder::new());
    transform::wordwrap_into(first_arg.as_str()?.as_bytes(), width, brk, cut, &mut out).ok()?;
    Some(Value::Str(out.0.finish()))
}

/// Mutable-slot `strip_tags()` (ref: `ext/standard/string.c`
/// `PHP_FUNCTION(strip_tags)`).
///
/// # Observability invariants
/// - Declines (`None`) before modifying any slot on wrong arity, non-string
///   subject, non-string/null/array `$allowed_tags`, arrays containing
///   non-string/reference elements, or results exceeding `memory_limit`.
/// - C always returns a fresh non-interned `zend_string` (`zend_string_init` +
///   `RETURN_NEW_STR`), even when input is empty or contains no tags. Hence
///   shared (`rc >= 2`), interned, and inline strings always return a fresh
///   `ZStr::new(...)` (and empty results return non-interned `ZStr::new(&[])`,
///   never `ZStr::empty()`), while uniquely held (`rc == 1`) temporaries are
///   stolen (when free of `<` and `\0`) or stripped directly in place via
///   `make_mut()` + `shrink_in_place()` (preserving `rc == 1` and clearing
///   cached hash, `F_LOWER`, and `F_VALID_UTF8`).
/// - Shared `rc >= 2` inputs `<= 512` bytes strip into a stack buffer; inputs
///   `> 512` bytes stream straight into `ZStrBuilder` (zero `Vec<u8>`).
fn strip_tags_mut(_vm: &Vm, args: &mut [Value]) -> Option<Value> {
    let (first_arg, rest) = args.split_first_mut()?;
    if rest.len() > 1 || !first_arg.is_string() {
        return None;
    }
    let allowed = parse_strip_tags_allowed(rest.first())?;
    if search::find_any_byte2(first_arg.as_str()?.as_bytes(), b'<', 0).is_none() {
        return Some(Value::Str(steal_unique_str(first_arg).unwrap_or_else(
            || ZStr::new(first_arg.as_str().map_or(&[][..], ZStr::as_bytes)),
        )));
    }
    if let Some(mut owned) = steal_unique_str(first_arg) {
        let new_len = transform::strip_tags_in_place(owned.make_mut(), allowed.as_deref());
        if new_len == 0 {
            return Some(Value::Str(ZStr::new(&[])));
        }
        owned.shrink_in_place(new_len);
        return Some(Value::Str(owned));
    }
    let s_bytes = first_arg.as_str()?.as_bytes();
    if s_bytes.len() <= 512 {
        let mut stack = [0u8; 512];
        let n = strip_tags::strip_tags_into(s_bytes, allowed.as_deref(), &mut stack);
        return Some(Value::Str(ZStr::new(&stack[..n])));
    }
    if !fits(zstr_size(s_bytes.len())) {
        return None;
    }
    let mut out = Out(ZStrBuilder::new());
    transform::strip_tags_into_sink(s_bytes, allowed.as_deref(), &mut out);
    Some(Value::Str(out.0.finish()))
}

pub(super) const MUT_ENTRIES: &[MutEntry] = &[
    (b"strrev", strrev_mut),
    (b"str_rot13", str_rot13_mut),
    (b"urlencode", urlencode_mut),
    (b"rawurlencode", rawurlencode_mut),
    (b"stripslashes", stripslashes_mut),
    (b"stripcslashes", stripcslashes_mut),
    (b"quoted_printable_decode", quoted_printable_decode_mut),
    (b"ucwords", ucwords_mut),
    (b"addcslashes", addcslashes_mut),
    (b"basename", basename_mut),
    (b"chop", chop_mut),
    (b"str_ireplace", str_ireplace_mut),
    (b"html_entity_decode", html_entity_decode_mut),
    (b"strtr", strtr_mut),
    (b"wordwrap", wordwrap_mut),
    (b"strip_tags", strip_tags_mut),
];

pub(super) const ENTRIES: &[Entry] = &[
    (b"strrev", strrev),
    (b"bin2hex", bin2hex),
    (b"str_rot13", str_rot13),
    (b"base64_encode", base64_encode),
    (b"urlencode", urlencode),
    (b"rawurlencode", rawurlencode),
    (b"urldecode", urldecode),
    (b"rawurldecode", rawurldecode),
    (b"addslashes", addslashes),
    (b"stripslashes", stripslashes),
    (b"mt_getrandmax", getrandmax),
    (b"getrandmax", getrandmax),
    (b"nl2br", nl2br),
    (b"chop", chop),
    (b"basename", basename),
    (b"quoted_printable_decode", quoted_printable_decode),
    (b"str_word_count", str_word_count),
    (b"stripcslashes", stripcslashes),
    (b"base64_decode", base64_decode),
    (b"chunk_split", chunk_split),
    (b"soundex", soundex),
    (b"ucwords", ucwords),
    (b"quotemeta", quotemeta),
    (b"hex2bin", hex2bin),
    (b"str_ireplace", str_ireplace),
    (b"html_entity_decode", html_entity_decode),
    (b"htmlentities", htmlentities),
    (b"wordwrap", wordwrap),
    (b"substr_replace", substr_replace),
    (b"implode", implode),
    (b"join", implode),
    (b"explode", explode),
    (b"strtr", strtr),
    (b"strip_tags", strip_tags),
];

#[cfg(test)]
mod chunk_split_tests {
    use super::chunk_split_str;

    /// `chunk_split()` as `/usr/bin/php8.5` gives it.
    #[test]
    fn chunk_split_matches_php() {
        for (src, len, end, want) in [
            ("", 4, "-", "-"),
            ("Hello, World", 4, "-", "Hell-o, W-orld-"),
            ("abc", 5, "|", "abc|"),
            ("abcd", 2, "\r\n", "ab\r\ncd\r\n"),
            ("abc", 3, "", "abc"),
        ] {
            let got = chunk_split_str(src.as_bytes(), len, end.as_bytes());
            assert_eq!(got.as_bytes(), want.as_bytes(), "{src:?} {len} {end:?}");
        }
    }
}
