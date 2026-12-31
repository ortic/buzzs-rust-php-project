// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Direct leaf builtins: text functions: ctype_*, string searches and comparisons.
//!
//! The `mb_*` functions in the default encoding are not here: the
//! internal encoding is the mbstring extension's request state, which a
//! direct function cannot see (they keep their handler leaf classes).

use super::Entry;
use crate::vm::Vm;
use php_runtime::Kind;
use php_runtime::{Value, ZStr};
use php_stdstr::{compare, search};

// ---- ext/ctype ------------------------------------------------------------
// ref: ext/ctype/ctype.c. Only strings of ASCII bytes are answered here: those
// are classified the same in every locale; a byte >= 0x80 depends on the
// current `LC_CTYPE`, so such a string is the handler's.

/// `ctype_*($s)` of the string `s`, whose bytes are to be in `class`:
/// `None` for a byte the locale decides (none of them is in it).
fn ctype(args: &[&Value], class: &[bool; 256]) -> Option<Value> {
    let &[arg] = args else {
        return None;
    };
    let s = arg.as_str()?.as_bytes();
    match s.iter().find(|&&c| !class[usize::from(c)]) {
        Some(c) => c.is_ascii().then_some(Value::Bool(false)),
        None => Some(Value::Bool(!s.is_empty())),
    }
}

macro_rules! ctype_fn {
    ($($name:ident => |$c:ident| $is:expr),* $(,)?) => {$(
        fn $name(_vm: &Vm, args: &[&Value]) -> Option<Value> {
            const CLASS: [bool; 256] = {
                let mut class = [false; 256];
                let mut $c = 0u8;
                while $c < 0x80 {
                    class[$c as usize] = $is;
                    $c += 1;
                }
                class
            };
            ctype(args, &CLASS)
        }
    )*};
}

ctype_fn! {
    ctype_alnum => |c| c.is_ascii_alphanumeric(),
    ctype_alpha => |c| c.is_ascii_alphabetic(),
    ctype_cntrl => |c| c.is_ascii_control(),
    ctype_digit => |c| c.is_ascii_digit(),
    ctype_graph => |c| c.is_ascii_graphic(),
    ctype_lower => |c| c.is_ascii_lowercase(),
    ctype_print => |c| c.is_ascii_graphic() || c == b' ',
    ctype_punct => |c| c.is_ascii_punctuation(),
    ctype_space => |c| matches!(c, b' ' | 0x09..=0x0d),
    ctype_upper => |c| c.is_ascii_uppercase(),
    ctype_xdigit => |c| c.is_ascii_hexdigit(),
}

// ---- comparisons ----------------------------------------------------------
// ref: Zend/zend_operators.c zend_binary_strcmp & co,
// ext/standard/string.c PHP_FUNCTION(strcmp) ..., ext/standard/strnatcmp.c

macro_rules! compare_fn {
    ($($name:ident => $f:expr),* $(,)?) => {$(
        fn $name(_vm: &Vm, args: &[&Value]) -> Option<Value> {
            let &[Kind::Str(a), Kind::Str(b)] = php_runtime::Kinds::of(args).as_slice() else {
                return None;
            };
            let f: fn(&[u8], &[u8]) -> i64 = $f;
            Some(Value::Int(f(a.as_bytes(), b.as_bytes())))
        }
    )*};
}

compare_fn! {
    strcmp => compare::strcmp,
    strcasecmp => compare::strcasecmp,
    strnatcmp => |a, b| compare::strnatcmp(a, b, false),
    strnatcasecmp => |a, b| compare::strnatcmp(a, b, true),
}

macro_rules! ncompare_fn {
    ($($name:ident => $f:expr),* $(,)?) => {$(
        fn $name(_vm: &Vm, args: &[&Value]) -> Option<Value> {
            let &[Kind::Str(a), Kind::Str(b), Kind::Int(n)] = php_runtime::Kinds::of(args).as_slice() else {
                return None;
            };
            // A negative length is the ValueError.
            let n = usize::try_from(*n).ok()?;
            let f: fn(&[u8], &[u8], usize) -> i64 = $f;
            Some(Value::Int(f(a.as_bytes(), b.as_bytes(), n)))
        }
    )*};
}

ncompare_fn! {
    strncmp => compare::binary_strncmp,
    strncasecmp => compare::binary_strncasecmp,
}

/// `substr_compare($haystack, $needle, $offset, ?$length, $case_insensitive)`.
fn substr_compare(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let (h, n, offset, length, ci) = match *php_runtime::Kinds::of(args).as_slice() {
        [Kind::Str(h), Kind::Str(n), Kind::Int(o)] => (h, n, *o, None, false),
        [Kind::Str(h), Kind::Str(n), Kind::Int(o), Kind::Int(l)] => (h, n, *o, Some(*l), false),
        [Kind::Str(h), Kind::Str(n), Kind::Int(o), Kind::Undef | Kind::Null] => {
            (h, n, *o, None, false)
        }
        [Kind::Str(h), Kind::Str(n), Kind::Int(o), Kind::Int(l), Kind::Bool(ci)] => {
            (h, n, *o, Some(*l), *ci)
        }
        [Kind::Str(h), Kind::Str(n), Kind::Int(o), Kind::Undef | Kind::Null, Kind::Bool(ci)] => {
            (h, n, *o, None, *ci)
        }
        _ => return None,
    };
    compare::substr_compare(h.as_bytes(), n.as_bytes(), offset, length, ci)
        .ok()
        .map(Value::Int)
}

// ---- searches -------------------------------------------------------------
// ref: ext/standard/string.c PHP_FUNCTION(strpos) family, strstr, strspn,
// substr_count, strpbrk

/// The arguments `(string, string, int $offset = 0, ?int $length = null)`.
#[inline]
fn window<'a>(args: &[&'a Value]) -> Option<(&'a [u8], &'a [u8], i64, Option<i64>)> {
    match *php_runtime::Kinds::of(args).as_slice() {
        [Kind::Str(a), Kind::Str(b)] => Some((a.as_bytes(), b.as_bytes(), 0, None)),
        [Kind::Str(a), Kind::Str(b), Kind::Int(o)] => Some((a.as_bytes(), b.as_bytes(), *o, None)),
        [Kind::Str(a), Kind::Str(b), Kind::Int(o), Kind::Int(l)] => {
            Some((a.as_bytes(), b.as_bytes(), *o, Some(*l)))
        }
        [Kind::Str(a), Kind::Str(b), Kind::Int(o), Kind::Undef | Kind::Null] => {
            Some((a.as_bytes(), b.as_bytes(), *o, None))
        }
        _ => None,
    }
}

/// The arguments `(string, string, int $offset = 0)`.
#[inline]
fn offset_args<'a>(args: &[&'a Value]) -> Option<(&'a [u8], &'a [u8], i64)> {
    match *php_runtime::Kinds::of(args).as_slice() {
        [Kind::Str(a), Kind::Str(b)] => Some((a.as_bytes(), b.as_bytes(), 0)),
        [Kind::Str(a), Kind::Str(b), Kind::Int(o)] => Some((a.as_bytes(), b.as_bytes(), *o)),
        _ => None,
    }
}

/// `int|false` of a position; an offset error is the handler's.
#[inline]
fn position<E>(r: Result<Option<i64>, E>) -> Option<Value> {
    match r {
        Ok(Some(p)) => Some(Value::Int(p)),
        Ok(None) => Some(Value::Bool(false)),
        Err(_) => None,
    }
}

fn stripos(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let (h, n, o) = offset_args(args)?;
    position(search::stripos(h, n, o))
}

fn strrpos(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let (h, n, o) = offset_args(args)?;
    position(search::strrpos(h, n, o))
}

fn strripos(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let (h, n, o) = offset_args(args)?;
    position(search::strripos(h, n, o))
}

fn substr_count(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let (h, n, o, l) = window(args)?;
    search::substr_count(h, n, o, l).ok().map(Value::Int)
}

fn strspn(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let (s, c, o, l) = window(args)?;
    Some(Value::Int(search::strspn(s, c, o, l)))
}

fn strcspn(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let (s, c, o, l) = window(args)?;
    Some(Value::Int(search::strcspn(s, c, o, l)))
}

/// The arguments `(string, string, bool $before = false)`.
#[inline]
fn before_args<'a>(args: &[&'a Value]) -> Option<(&'a ZStr, &'a ZStr, bool)> {
    match *php_runtime::Kinds::of(args).as_slice() {
        [Kind::Str(a), Kind::Str(b)] => Some((a, b, false)),
        [Kind::Str(a), Kind::Str(b), Kind::Bool(before)] => Some((a, b, *before)),
        _ => None,
    }
}

/// The part of `h` from or before the match at `found`, `false` if none:
/// a new string even of the whole haystack (`RETURN_STRINGL`).
#[inline]
fn split_at_found(h: &ZStr, found: Option<usize>, before: bool) -> Value {
    match found {
        None => Value::Bool(false),
        Some(f) if before => Value::Str(ZStr::from(&h.as_bytes()[..f])),
        Some(f) => Value::Str(ZStr::from(&h.as_bytes()[f..])),
    }
}

pub(crate) fn strstr(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let (h, n, before) = before_args(args)?;
    Some(split_at_found(
        h,
        search::memnstr(h.as_bytes(), n.as_bytes()),
        before,
    ))
}

fn stristr(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let (h, n, before) = before_args(args)?;
    Some(split_at_found(
        h,
        search::memnistr(h.as_bytes(), n.as_bytes()),
        before,
    ))
}

/// The last occurrence of the first byte of the needle (NUL if empty).
fn strrchr(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let (h, n, before) = before_args(args)?;
    let c = n.as_bytes().first().copied().unwrap_or(0);
    Some(split_at_found(
        h,
        h.as_bytes().iter().rposition(|&x| x == c),
        before,
    ))
}

fn strpbrk(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let &[Kind::Str(s), Kind::Str(chars)] = php_runtime::Kinds::of(args).as_slice() else {
        return None;
    };
    // An empty character list is the ValueError.
    if chars.is_empty() {
        return None;
    }
    let shift = usize::try_from(search::strcspn(s.as_bytes(), chars.as_bytes(), 0, None)).ok()?;
    Some(if shift < s.len() {
        split_at_found(s, Some(shift), false)
    } else {
        Value::Bool(false)
    })
}

// ---- ext/mbstring, with an explicit encoding --------------------------------
// ref: ext/mbstring/mbstring.c

/// Whether `enc` names UTF-8 as the mbstring functions take it.
fn is_utf8_name(enc: &[u8]) -> bool {
    enc.eq_ignore_ascii_case(b"utf-8") || enc.eq_ignore_ascii_case(b"utf8")
}

/// Whether `enc` (`None`: the current internal encoding) is UTF-8.
#[inline]
fn is_utf8_encoding(enc: Option<&[u8]>) -> bool {
    match enc {
        Some(e) => is_utf8_name(e),
        None => php_mbstring::state::current_internal_encoding()
            .is_some_and(php_mbstring::Encoding::is_utf8),
    }
}

/// `mb_strwidth($s, ?string $encoding = null)` for UTF-8.
fn mb_strwidth(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let (s, enc) = match *php_runtime::Kinds::of(args).as_slice() {
        [Kind::Str(s)] | [Kind::Str(s), Kind::Null] => (s, None),
        [Kind::Str(s), Kind::Str(enc)] => (s, Some(enc.as_bytes())),
        _ => return None,
    };
    if !is_utf8_encoding(enc) {
        return None;
    }
    let w = php_mbstring::strings::get_strwidth(s.as_bytes(), php_mbstring::encoding::utf8());
    Some(Value::Int(i64::try_from(w).ok()?))
}

/// `mb_preferred_mime_name($encoding)` of a known encoding that has one.
fn mb_preferred_mime_name(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let &[Kind::Str(name)] = php_runtime::Kinds::of(args).as_slice() else {
        return None;
    };
    let enc = php_mbstring::encoding::by_cname(name.as_bytes())?;
    Some(Value::from(enc.preferred_mime_name()?))
}

/// The input size above which `memory_limit` reservations apply.
const LARGE: usize = 64 * 1024;

/// `mb_strcut($s, $start, ?int $length = null, ?string $encoding = null)` for UTF-8.
fn mb_strcut(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let (s, start, len, enc) = match *php_runtime::Kinds::of(args).as_slice() {
        [Kind::Str(s), Kind::Int(start)] | [Kind::Str(s), Kind::Int(start), Kind::Null] => {
            (s, *start, None, None)
        }
        [Kind::Str(s), Kind::Int(start), Kind::Int(l)] => (s, *start, Some(*l), None),
        [Kind::Str(s), Kind::Int(start), Kind::Null, Kind::Null] => (s, *start, None, None),
        [Kind::Str(s), Kind::Int(start), Kind::Int(l), Kind::Null] => (s, *start, Some(*l), None),
        [Kind::Str(s), Kind::Int(start), Kind::Null, Kind::Str(enc)] => {
            (s, *start, None, Some(enc.as_bytes()))
        }
        [Kind::Str(s), Kind::Int(start), Kind::Int(l), Kind::Str(enc)] => {
            (s, *start, Some(*l), Some(enc.as_bytes()))
        }
        _ => return None,
    };
    if !is_utf8_encoding(enc) || s.len() > LARGE {
        return None;
    }
    let sb = s.as_bytes();
    let slen = i64::try_from(sb.len()).ok()?;
    let mut from = start;
    let mut length = len.unwrap_or(slen);
    if from < 0 {
        from = (slen + from).max(0);
    }
    if length < 0 {
        length = ((slen - from) + length).max(0);
    }
    if from > slen || length == 0 {
        return Some(Value::Str(ZStr::empty()));
    }
    let from = usize::try_from(from).ok()?;
    let length = usize::try_from(length).ok()?;
    let (lo, hi) = if sb.is_ascii() {
        let lo = from.min(sb.len());
        let hi = lo.saturating_add(length).min(sb.len());
        (lo, hi)
    } else {
        php_mbstring::codecs::utf8::cut_utf8_range(sb, from, length)
    };
    // A new string even of the whole input (`mb_cut_utf8`).
    let cut = ZStr::from(&sb[lo..hi]);
    if s.is_valid_utf8() {
        cut.mark_valid_utf8();
    }
    Some(Value::Str(cut))
}

/// `unpack(string $format, string $string, int $offset = 0)` for a single
/// scalar format code directly without `Args` framing or packed→hash resize.
pub(crate) fn unpack(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let (fmt, data, off) = match *php_runtime::Kinds::of(args).as_slice() {
        [Kind::Str(f), Kind::Str(d)] => (f.as_bytes(), d.as_bytes(), 0i64),
        [Kind::Str(f), Kind::Str(d), Kind::Int(o)] => (f.as_bytes(), d.as_bytes(), *o),
        _ => return None,
    };
    if fmt.len() != 1 || off < 0 {
        return None;
    }
    let off_u = usize::try_from(off).ok()?;
    if off_u > data.len() {
        return None;
    }
    let s = &data[off_u..];
    let val = match fmt[0] {
        b'c' if !s.is_empty() =>
        {
            #[allow(clippy::cast_possible_wrap)]
            Value::Int(i64::from(s[0] as i8))
        }
        b'C' if !s.is_empty() => Value::Int(i64::from(s[0])),
        b's' if s.len() >= 2 => Value::Int(i64::from(i16::from_le_bytes([s[0], s[1]]))),
        b'S' | b'v' if s.len() >= 2 => Value::Int(i64::from(u16::from_le_bytes([s[0], s[1]]))),
        b'n' if s.len() >= 2 => Value::Int(i64::from(u16::from_be_bytes([s[0], s[1]]))),
        b'i' | b'l' if s.len() >= 4 => {
            Value::Int(i64::from(i32::from_le_bytes([s[0], s[1], s[2], s[3]])))
        }
        b'I' | b'L' | b'V' if s.len() >= 4 => {
            Value::Int(i64::from(u32::from_le_bytes([s[0], s[1], s[2], s[3]])))
        }
        b'N' if s.len() >= 4 => Value::Int(i64::from(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))),
        b'q' | b'Q' | b'P' if s.len() >= 8 => {
            let b = [s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]];
            #[allow(clippy::cast_possible_wrap)]
            Value::Int(u64::from_le_bytes(b) as i64)
        }
        b'J' if s.len() >= 8 => {
            let b = [s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]];
            #[allow(clippy::cast_possible_wrap)]
            Value::Int(u64::from_be_bytes(b) as i64)
        }
        b'f' | b'g' if s.len() >= 4 => {
            Value::Float(f64::from(f32::from_le_bytes([s[0], s[1], s[2], s[3]])))
        }
        b'G' if s.len() >= 4 => {
            Value::Float(f64::from(f32::from_be_bytes([s[0], s[1], s[2], s[3]])))
        }
        b'd' | b'e' if s.len() >= 8 => {
            let b = [s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]];
            Value::Float(f64::from_le_bytes(b))
        }
        b'E' if s.len() >= 8 => {
            let b = [s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]];
            Value::Float(f64::from_be_bytes(b))
        }
        _ => return None,
    };
    Some(Value::Array(php_runtime::HashTable::single_int_one(val)))
}

pub(super) const ENTRIES: &[Entry] = &[
    (b"ctype_alnum", ctype_alnum),
    (b"ctype_alpha", ctype_alpha),
    (b"ctype_cntrl", ctype_cntrl),
    (b"ctype_digit", ctype_digit),
    (b"ctype_graph", ctype_graph),
    (b"ctype_lower", ctype_lower),
    (b"ctype_print", ctype_print),
    (b"ctype_punct", ctype_punct),
    (b"ctype_space", ctype_space),
    (b"ctype_upper", ctype_upper),
    (b"ctype_xdigit", ctype_xdigit),
    (b"strcmp", strcmp),
    (b"strcasecmp", strcasecmp),
    (b"strncmp", strncmp),
    (b"strncasecmp", strncasecmp),
    (b"strnatcmp", strnatcmp),
    (b"strnatcasecmp", strnatcasecmp),
    (b"substr_compare", substr_compare),
    (b"substr_count", substr_count),
    (b"stripos", stripos),
    (b"strrpos", strrpos),
    (b"strripos", strripos),
    (b"strstr", strstr),
    (b"strchr", strstr),
    (b"stristr", stristr),
    (b"strrchr", strrchr),
    (b"strpbrk", strpbrk),
    (b"strspn", strspn),
    (b"strcspn", strcspn),
    (b"mb_strwidth", mb_strwidth),
    (b"mb_preferred_mime_name", mb_preferred_mime_name),
    (b"mb_strcut", mb_strcut),
];

#[cfg(test)]
mod tests {
    use super::*;
    #[allow(unused_imports)]
    use php_runtime::{KeyOwned, KeyRef, Kind, KindMut, Owned};

    #[test]
    fn ctype_declines_a_locale_byte() {
        let class: [bool; 256] =
            std::array::from_fn(|c| u8::try_from(c).is_ok_and(|c| c.is_ascii_alphabetic()));
        let is = |s: &[u8]| {
            ctype(&[&Value::string(s)], &class).map(|v| matches!(v.into_owned(), Owned::Bool(true)))
        };
        assert_eq!(is(b"abc"), Some(true));
        assert_eq!(is(b"ab1"), Some(false));
        assert_eq!(is(b""), Some(false));
        assert_eq!(is(b"ab\xe9"), None);
        assert_eq!(is(b"1\xe9"), Some(false));
    }
}
