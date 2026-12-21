// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Direct leaf builtins: functions of strings that give a string
//! (ref: `ext/standard/string.c`, `url.c`, `base64.c`).

use super::extra::Out;
use super::{str_value, Entry};
use crate::vm::Vm;
use php_runtime::string::{long_str_len, ZStrBuilder};
use php_runtime::Kind;
use php_runtime::{Value, ZArray, ZStr};
use php_stdstr::analysis::{self, WordCount};
use php_stdstr::error::Notices;
use php_stdstr::transform::{self, ReplaceArg, TrimMode};
use php_stdstr::{html, search};
use std::cell::RefCell;

thread_local! {
    /// The charset hint of a call without `$encoding`, and the INI
    /// generation it was worked out for (as `php-ext-stdstr` keeps it).
    static DEFAULT_HINT: RefCell<(u64, Option<Vec<u8>>)> = const { RefCell::new((u64::MAX, None)) };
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

/// Runs `f` with the charset hint of the INI settings (`get_default_charset()`).
pub(super) fn with_default_charset<R>(vm: &Vm, f: impl FnOnce(Option<&[u8]>) -> R) -> R {
    let generation = vm.ini.generation();
    DEFAULT_HINT.with(|cell| {
        let mut c = cell.borrow_mut();
        if c.0 != generation {
            let hint = html::effective_charset_hint(
                None,
                vm.ini.get("internal_encoding"),
                vm.ini.get("default_charset"),
            )
            .map(<[u8]>::to_vec);
            php_memlimit::persistent(|| {
                *c = (generation, hint);
            });
        }
        f(c.1.as_deref())
    })
}

/// `urlencode()` / `rawurlencode()` of `s`, which is its own result when
/// nothing is escaped.
fn url_encode(s: &ZStr, raw: bool) -> Value {
    let src = s.as_bytes();
    if src.len() <= 85 {
        let mut buf = [0u8; 256];
        return match php_stdstr::url::url_encode_one_pass(src, raw, &mut buf) {
            None => Value::Str(s.clone()),
            Some(n) => Value::Str(ZStr::from(&buf[..n])),
        };
    }
    match php_stdstr::url::url_encoded_len(src, raw) {
        None => Value::Str(s.clone()),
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
of_string!(str_rot13, |s| str_value(php_stdstr::transform::str_rot13(
    s.as_bytes()
)));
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
    str_value(if plus_is_space {
        php_stdstr::url::urldecode(src)
    } else {
        php_stdstr::url::rawurldecode(src)
    })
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
of_string!(stripslashes, |s| {
    if php_stdstr::search::find_byte(s.as_bytes(), b'\\').is_some() {
        str_value(php_stdstr::slashes::stripslashes(s.as_bytes()))
    } else {
        Value::Str(s.clone())
    }
});

// Nothing to decode (no `=`, or no backslash): the argument is the result.
of_string!(quoted_printable_decode, |s| {
    if php_stdstr::search::find_byte(s.as_bytes(), b'=').is_none() {
        Value::Str(s.clone())
    } else {
        str_value(php_stdstr::quoted_printable::quoted_printable_decode(
            s.as_bytes(),
        ))
    }
});
of_string!(stripcslashes, |s| {
    if php_stdstr::search::find_byte(s.as_bytes(), b'\\').is_none() {
        Value::Str(s.clone())
    } else {
        str_value(php_stdstr::slashes::stripcslashes(s.as_bytes()))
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
    let (s, what) = match *php_runtime::Kinds::of(args).as_slice() {
        [Kind::Str(s)] => (s, None),
        [Kind::Str(s), Kind::Str(w)] => (s, Some(w)),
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
    let slice = transform::basename_slice(p.as_bytes(), suffix);
    Some(Value::Str(if slice.len() == p.len() {
        p.clone()
    } else if slice.is_empty() {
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
/// `charmask` reports nothing): the result built at its exact size, or the
/// argument itself when nothing in it is escaped. A list with a `.` (its
/// range warnings) is the framed call's.
pub(super) fn addcslashes(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let &[Kind::Str(s), Kind::Str(chars)] = php_runtime::Kinds::of(args).as_slice() else {
        return None;
    };
    let list = chars.as_bytes();
    if php_stdstr::search::find_byte(list, b'.').is_some() {
        return None;
    }
    if s.is_empty() || list.is_empty() {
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
            None => s.clone(),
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
    let &[Kind::Str(needle), Kind::Str(replace), Kind::Str(subject)] =
        php_runtime::Kinds::of(args).as_slice()
    else {
        return None;
    };
    let (sb, rb, hay) = (needle.as_bytes(), replace.as_bytes(), subject.as_bytes());
    if hay.is_empty() {
        return Some(Value::Str(subject.clone()));
    }
    if sb.is_empty() {
        return None;
    }
    if rb.len() > sb.len() {
        // The most the result can be, as the handler's reservation bounds it.
        let grown = hay
            .len()
            .saturating_add((hay.len() / sb.len()).saturating_mul(rb.len() - sb.len()));
        if !fits(zstr_size(grown)) {
            return None;
        }
    }
    match transform::str_replace(
        hay,
        ReplaceArg::One::<&[u8]>(sb),
        ReplaceArg::One::<&[u8]>(rb),
        true,
    ) {
        Ok((_, 0)) => Some(Value::Str(subject.clone())),
        Ok((out, _)) => Some(str_value(out)),
        Err(_) => None,
    }
}

/// `html_entity_decode()` with default or explicit UTF-8 encoding
/// (ref: `ext/standard/html.c`).
fn html_entity_decode(vm: &Vm, args: &[&Value]) -> Option<Value> {
    let (s, flags, enc_hint) = match *php_runtime::Kinds::of(args).as_slice() {
        [Kind::Str(s)] => (s, html::DEFAULT_FLAGS, None),
        [Kind::Str(s), Kind::Int(f)] => (s, *f, None),
        [Kind::Str(s), Kind::Int(f), Kind::Null] => (s, *f, None),
        [Kind::Str(s), Kind::Int(f), Kind::Str(enc)] => {
            let eb = enc.as_bytes();
            if eb.is_empty() {
                (s, *f, None)
            } else if eb.eq_ignore_ascii_case(b"utf-8") || eb.eq_ignore_ascii_case(b"utf8") {
                (s, *f, Some(b"UTF-8".as_slice()))
            } else {
                return None;
            }
        }
        _ => return None,
    };
    if search::find_byte(s.as_bytes(), b'&').is_none() {
        return Some(Value::Str(s.clone()));
    }
    let mut n = Notices::new();
    // Written into the result string itself, not a `Vec` copied into one.
    let mut out = Out(ZStrBuilder::new());
    let wrote = if enc_hint.is_some() {
        html::html_entity_decode_into(s.as_bytes(), flags, enc_hint, &mut n, &mut out)
    } else {
        with_default_charset(vm, |cs| {
            html::html_entity_decode_into(s.as_bytes(), flags, cs, &mut n, &mut out)
        })
    };
    if !n.is_empty() {
        return None;
    }
    Some(Value::Str(if wrote { out.0.finish() } else { s.clone() }))
}

/// `htmlentities()` with default or explicit UTF-8 encoding
/// (ref: `ext/standard/html.c`).
fn htmlentities(vm: &Vm, args: &[&Value]) -> Option<Value> {
    let (s, flags, enc_hint, double_encode) = match *php_runtime::Kinds::of(args).as_slice() {
        [Kind::Str(s)] => (s, html::DEFAULT_FLAGS, None, true),
        [Kind::Str(s), Kind::Int(f)] => (s, *f, None, true),
        [Kind::Str(s), Kind::Int(f), Kind::Null] => (s, *f, None, true),
        [Kind::Str(s), Kind::Int(f), Kind::Str(enc)] => {
            let eb = enc.as_bytes();
            if eb.is_empty() {
                (s, *f, None, true)
            } else if eb.eq_ignore_ascii_case(b"utf-8") || eb.eq_ignore_ascii_case(b"utf8") {
                (s, *f, Some(b"UTF-8".as_slice()), true)
            } else {
                return None;
            }
        }
        [Kind::Str(s), Kind::Int(f), Kind::Str(enc), Kind::Bool(de)] => {
            let eb = enc.as_bytes();
            if eb.is_empty() {
                (s, *f, None, *de)
            } else if eb.eq_ignore_ascii_case(b"utf-8") || eb.eq_ignore_ascii_case(b"utf8") {
                (s, *f, Some(b"UTF-8".as_slice()), *de)
            } else {
                return None;
            }
        }
        _ => return None,
    };
    let mut n = Notices::new();
    let r = if enc_hint.is_some() {
        html::htmlentities(s.as_bytes(), flags, enc_hint, double_encode, &mut n)
    } else {
        with_default_charset(vm, |cs| {
            html::htmlentities(s.as_bytes(), flags, cs, double_encode, &mut n)
        })
    };
    n.is_empty().then(|| str_value(r))
}

/// `php_strtr_ex()`: the subject itself (`zend_string_copy`) when no byte
/// changes, else the translated copy.
pub(crate) fn strtr_chars(s: &ZStr, from: &[u8], to: &[u8]) -> ZStr {
    let n = from.len().min(to.len());
    if n == 0 || (n == 1 && !s.as_bytes().contains(&from[0])) {
        return s.clone();
    }
    let r = transform::strtr(s.as_bytes(), from, to);
    if n > 1 && r == s.as_bytes() {
        return s.clone();
    }
    ZStr::from(r)
}

/// `strtr($string, $from, $to)` and `strtr($string, $replace_pairs)`
/// (ref: `ext/standard/string.c`).
fn strtr(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    match *php_runtime::Kinds::of(args).as_slice() {
        [Kind::Str(s), Kind::Str(from), Kind::Str(to)] => {
            if s.is_empty() {
                return Some(Value::Str(ZStr::empty()));
            }
            Some(Value::Str(strtr_chars(s, from.as_bytes(), to.as_bytes())))
        }
        [Kind::Str(s), Kind::Array(pairs)] => {
            if s.is_empty() {
                return Some(Value::Str(ZStr::empty()));
            }
            if pairs.is_empty() {
                return Some(Value::Str(s.clone()));
            }
            if pairs.len() == 1 {
                let (k, v) = pairs.iter().next()?;
                let Kind::Str(val) = v.kind() else {
                    return None;
                };
                let mut int_buf = [0u8; php_runtime::string::LONG_MAX_LEN];
                let key: &[u8] = match k.kind() {
                    php_runtime::KeyRef::Str(ks) => {
                        if ks.is_empty() {
                            return None;
                        }
                        ks.as_bytes()
                    }
                    php_runtime::KeyRef::Int(i) => {
                        php_runtime::string::format_long(*i, &mut int_buf)
                    }
                };
                let hay = s.as_bytes();
                let mut count = 0usize;
                let mut scan = 0usize;
                while let Some(r) = search::memnstr(&hay[scan..], key) {
                    count += 1;
                    scan += r + key.len();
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
                let out_cap =
                    grown.saturating_sub(count.saturating_mul(key.len().saturating_sub(val.len())));
                let mut out = Vec::with_capacity(out_cap);
                let mut p = 0;
                while let Some(r) = search::memnstr(&hay[p..], key) {
                    out.extend_from_slice(&hay[p..p + r]);
                    out.extend_from_slice(val.as_bytes());
                    p += r + key.len();
                }
                out.extend_from_slice(&hay[p..]);
                return Some(Value::Str(ZStr::from(out)));
            }
            let mut keys = transform::StrtrKeys::new();
            let mut int_buf = [0u8; php_runtime::string::LONG_MAX_LEN];
            for (k, v) in pairs {
                if !matches!(v.kind(), Kind::Str(_)) {
                    return None;
                }
                match k.kind() {
                    php_runtime::KeyRef::Str(ks) => {
                        if ks.is_empty() {
                            return None;
                        }
                        keys.add(ks.as_bytes(), s.len());
                    }
                    php_runtime::KeyRef::Int(i) => {
                        keys.add(php_runtime::string::format_long(*i, &mut int_buf), s.len());
                    }
                }
            }
            let mut alloc = s.len();
            let r = transform::strtr_scan_with(
                s.as_bytes(),
                &keys,
                |key| pairs.get_sym(key),
                |key, v, capacity| -> Result<ZStr, ()> {
                    let Kind::Str(val) = v.kind() else {
                        return Err(());
                    };
                    alloc = alloc.saturating_sub(key.len()).saturating_add(val.len());
                    if alloc > capacity && !fits(zstr_size(alloc - capacity)) {
                        return Err(());
                    }
                    Ok(val.clone())
                },
            )
            .ok()?;
            Some(Value::Str(r.map_or_else(|| s.clone(), ZStr::from)))
        }
        _ => None,
    }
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
        return Some(Value::Str(text.clone()));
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
    if let ([b], false) = (brk, cut) {
        return Some(Value::Str(ZStr::from_slice_mapped(
            text.as_bytes(),
            |buf| {
                transform::wordwrap_single_break(buf, *b, width);
            },
        )));
    }
    transform::wordwrap(text.as_bytes(), width, brk, cut)
        .ok()
        .map(str_value)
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
    if !pieces.is_immutable_leaf() {
        crate::gc::implode_released(pieces);
    }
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
            let mut all_leaf = true;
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
                    let piece = Value::Str(ZStr::init_fast(&hay[start..i]));
                    all_leaf &= !piece.is_refcounted();
                    let _ = out.push(piece);
                    start = i + 1;
                    splits += 1;
                }
                if start == 0 {
                    // No separator found: share the original string handle (`ZVAL_STR_COPY`).
                    let piece = Value::Str(s.clone());
                    all_leaf &= !piece.is_refcounted();
                    let _ = out.push(piece);
                } else {
                    let piece = Value::Str(ZStr::init_fast(&hay[start..]));
                    all_leaf &= !piece.is_refcounted();
                    let _ = out.push(piece);
                }
            } else {
                let mut start = 0usize;
                while splits < max_splits {
                    let Some(at) = search::memnstr(&hay[start..], sb) else {
                        break;
                    };
                    let piece = Value::Str(ZStr::init_fast(&hay[start..start + at]));
                    all_leaf &= !piece.is_refcounted();
                    let _ = out.push(piece);
                    start += at + sb.len();
                    splits += 1;
                }
                if start == 0 {
                    let piece = Value::Str(s.clone());
                    all_leaf &= !piece.is_refcounted();
                    let _ = out.push(piece);
                } else {
                    let piece = Value::Str(ZStr::init_fast(&hay[start..]));
                    all_leaf &= !piece.is_refcounted();
                    let _ = out.push(piece);
                }
            }
            if all_leaf {
                out.mark_immutable_leaf();
            }
            return Some(Value::Array(ZArray::from_table(out)));
        }
    }
    let pieces = occurrences(hay, sb) + 1;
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
