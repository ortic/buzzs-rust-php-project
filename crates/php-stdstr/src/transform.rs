// Derived from php-src ext/standard/string.c. Similarity metric to original: 16%
//   Copyright © The PHP Group and Contributors.
//   Authors: Rasmus Lerdorf <rasmus@php.net>
//            Stig Sæther Bakken <ssb@php.net>
//            Zeev Suraski <zeev@php.net>
// Rust port: Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// SPDX-License-Identifier: BSD-3-Clause
//! String transformations from `ext/standard/string.c`: case mapping,
//! trimming, padding, wrapping, splitting, translation and replacement,
//! plus the path helpers `basename()`/`dirname()`/`pathinfo()`.
//!
//! All case mapping is ASCII-only (locale-insensitive), as in PHP ≥ 8.2.
//!
//! Unless stated otherwise, every string argument is obtained by the VM with
//! `zval_get_string()` semantics (`Z_PARAM_STR`) and every integer argument
//! with `Z_PARAM_LONG` semantics before calling into this module.

use crate::analysis::charmask;
use crate::error::{Notice, Notices, StdError, StdResult};
use crate::search::for_each_match;
use crate::sink::ByteSink;
use php_runtime::ZStr;
/// Converts a length to `i64` (string lengths always fit).
pub(crate) fn len_i64(n: usize) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

/// Converts a non-negative `i64` to `usize`, saturating.
pub(crate) fn to_usize(n: i64) -> usize {
    usize::try_from(n.max(0)).unwrap_or(usize::MAX)
}

/// `zend_string_tolower()`; backs `strtolower(string $string): string`.
pub fn strtolower(s: &[u8]) -> Vec<u8> {
    s.to_ascii_lowercase()
}

/// `zend_string_toupper()`; backs `strtoupper(string $string): string`.
pub fn strtoupper(s: &[u8]) -> Vec<u8> {
    s.to_ascii_uppercase()
}

/// Backs `ucfirst(string $string): string`.
pub fn ucfirst(s: &[u8]) -> Vec<u8> {
    let mut out = s.to_vec();
    if let Some(c) = out.first_mut() {
        *c = c.to_ascii_uppercase();
    }
    out
}

/// Backs `lcfirst(string $string): string`.
pub fn lcfirst(s: &[u8]) -> Vec<u8> {
    let mut out = s.to_vec();
    if let Some(c) = out.first_mut() {
        *c = c.to_ascii_lowercase();
    }
    out
}

/// Default `$separators` of `ucwords()`.
pub const UCWORDS_DEFAULT_DELIMITERS: &[u8] = b" \t\r\n\x0c\x0b";

/// [`ucwords`]'s mask of [`UCWORDS_DEFAULT_DELIMITERS`].
#[allow(clippy::cast_lossless)]
pub const UCWORDS_DEFAULT_MASK: [bool; 256] = {
    let mut mask = [false; 256];
    let mut i = 0;
    while i < UCWORDS_DEFAULT_DELIMITERS.len() {
        mask[UCWORDS_DEFAULT_DELIMITERS[i] as usize] = true;
        i += 1;
    }
    mask
};

/// The delimiter mask `ucwords()` uses for `delimiters` (`..` ranges may push
/// `ucwords(): Invalid '..'-range…` warnings).
pub fn ucwords_mask(delimiters: &[u8], notices: &mut Notices) -> [bool; 256] {
    charmask(delimiters, "ucwords", notices)
}

/// The in-place step of [`ucwords`]: `buf` holds the string; its first byte
/// and every byte after a delimiter (as `buf` then holds it) is uppercased.
pub fn ucwords_in_place(buf: &mut [u8], mask: &[bool; 256]) {
    let Some(first) = buf.first_mut() else {
        return;
    };
    first.make_ascii_uppercase();
    let mut prev = *first;
    for c in &mut buf[1..] {
        if mask[usize::from(prev)] {
            c.make_ascii_uppercase();
        }
        prev = *c;
    }
}

/// Backs `ucwords(string $string, string $separators = " \t\r\n\f\v")`.
///
/// `..` ranges in `delimiters` are expanded by [`charmask`] and may push
/// `ucwords(): Invalid '..'-range…` warnings.
pub fn ucwords(s: &[u8], delimiters: &[u8], notices: &mut Notices) -> Vec<u8> {
    if s.is_empty() {
        return Vec::new();
    }
    let mask = ucwords_mask(delimiters, notices);
    let mut out = s.to_vec();
    ucwords_in_place(&mut out, &mask);
    out
}

/// Which side(s) `trim()` strips.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrimMode {
    /// `ltrim()` (mode 1).
    Left,
    /// `rtrim()` / `chop()` (mode 2).
    Right,
    /// `trim()` (mode 3).
    Both,
}

impl TrimMode {
    /// The PHP function name used to attribute charmask warnings.
    pub const fn func_name(self) -> &'static str {
        match self {
            Self::Left => "ltrim",
            Self::Right => "rtrim",
            Self::Both => "trim",
        }
    }
}

/// Default `$characters` of the trim family: `" \n\r\t\v\0"` plus `\f`
/// (PHP 8.4 added form feed to `php_is_whitespace`).
#[inline]
fn is_trim_whitespace(c: u8) -> bool {
    const MASK: u64 = (1 << 0)
        | (1 << b'\t')
        | (1 << b'\n')
        | (1 << b'\x0b')
        | (1 << b'\x0c')
        | (1 << b'\r')
        | (1 << b' ');
    c <= b' ' && ((MASK >> c) & 1) != 0
}

/// Fast path of [`trim`] for PHP's default whitespace set (no charmask
/// parsing, no notices).
#[inline]
#[must_use]
pub fn trim_default(s: &[u8], mode: TrimMode) -> &[u8] {
    trim_by(s, mode, is_trim_whitespace)
}

/// `php_trim_int()`; backs `trim()`, `ltrim()`, `rtrim()` and `chop()`.
///
/// `what` is the `$characters` argument (`None` → PHP's default whitespace
/// set).  A multi-byte `what` goes through [`charmask`], whose warnings are
/// attributed to [`TrimMode::func_name`] (the VM should rewrite the name to
/// `chop` for that alias via [`Notice::func`]).
#[inline]
pub fn trim<'a>(
    s: &'a [u8],
    what: Option<&[u8]>,
    mode: TrimMode,
    notices: &mut Notices,
) -> &'a [u8] {
    // Monomorphised per mask kind: no boxed closure per call.
    match what {
        None => trim_by(s, mode, is_trim_whitespace),
        Some(&[c]) => trim_by(s, mode, |x| x == c),
        Some(&[a, b]) if a != b'.' && b != b'.' => trim_by(s, mode, |x| x == a || x == b),
        // Without a `..` range the set is its bytes: a 32-byte bit mask
        // instead of `php_charmask()`'s 256 flags.
        Some(w) if !w.contains(&b'.') => {
            let mut m = [0u64; 4];
            for &c in w {
                m[usize::from(c >> 6)] |= 1 << (c & 63);
            }
            trim_by(s, mode, |x| m[usize::from(x >> 6)] >> (x & 63) & 1 != 0)
        }
        Some(w) => {
            let m = charmask(w, mode.func_name(), notices);
            trim_by(s, mode, |x| m[usize::from(x)])
        }
    }
}

/// The trimming loops of [`trim`] for one character mask.
#[inline]
fn trim_by(s: &[u8], mode: TrimMode, mask: impl Fn(u8) -> bool) -> &[u8] {
    let mut start = 0;
    let mut end = s.len();
    if mode != TrimMode::Right {
        while start < end && mask(s[start]) {
            start += 1;
        }
    }
    if mode != TrimMode::Left {
        while start < end && mask(s[end - 1]) {
            end -= 1;
        }
    }
    &s[start..end]
}

/// `STR_PAD_LEFT`.
pub const STR_PAD_LEFT: i64 = 0;
/// `STR_PAD_RIGHT`.
pub const STR_PAD_RIGHT: i64 = 1;
/// `STR_PAD_BOTH`.
pub const STR_PAD_BOTH: i64 = 2;

fn pad_fill_into<S: ByteSink>(out: &mut S, mut n: usize, pad: &[u8]) {
    if n == 0 {
        return;
    }
    if let [b] = pad {
        let block = [*b; 64];
        while n >= block.len() {
            out.push_slice(&block);
            n -= block.len();
        }
        out.push_slice(&block[..n]);
        return;
    }
    while n >= pad.len() {
        out.push_slice(pad);
        n -= pad.len();
    }
    out.push_slice(&pad[..n]);
}

/// [`str_pad`] writing to `out`; `false`, with nothing written, when
/// `input` itself is the result (`RETURN_STR_COPY`).
pub fn str_pad_into<S: ByteSink>(
    input: &[u8],
    pad_length: i64,
    pad: &[u8],
    pad_type: i64,
    out: &mut S,
) -> StdResult<bool> {
    if pad_length < 0 || to_usize(pad_length) <= input.len() {
        return Ok(false);
    }
    if pad.is_empty() {
        return Err(StdError::arg_value(
            "str_pad",
            3,
            "pad_string",
            "must not be empty",
        ));
    }
    let num = to_usize(pad_length) - input.len();
    let (left, right) = match pad_type {
        STR_PAD_RIGHT => (0, num),
        STR_PAD_LEFT => (num, 0),
        STR_PAD_BOTH => (num / 2, num - num / 2),
        _ => {
            return Err(StdError::arg_value(
                "str_pad",
                4,
                "pad_type",
                "must be STR_PAD_LEFT, STR_PAD_RIGHT, or STR_PAD_BOTH",
            ));
        }
    };
    out.init(input.len() + num);
    pad_fill_into(out, left, pad);
    out.push_slice(input);
    pad_fill_into(out, right, pad);
    Ok(true)
}

/// Backs `str_pad(string $string, int $length, string $pad_string = " ",
/// int $pad_type = STR_PAD_RIGHT)`.
pub fn str_pad(input: &[u8], pad_length: i64, pad: &[u8], pad_type: i64) -> StdResult<Vec<u8>> {
    let mut out = Vec::new();
    if str_pad_into(input, pad_length, pad, pad_type, &mut out)? {
        Ok(out)
    } else {
        Ok(input.to_vec())
    }
}

/// The position of the first byte of `hay` that is `one` or `two`.
/// Uses glibc `memchr` when `one == two`, else SSE2/scalar `strcspn_raw`.
#[inline]
fn find2(hay: &[u8], one: u8, two: u8) -> Option<usize> {
    if one == two {
        return crate::search::find_byte(hay, one);
    }
    let pos = crate::search::strcspn_raw(hay, &[one, two]);
    (pos < hay.len()).then_some(pos)
}

/// The one-byte-break, no-cut case of [`wordwrap`]: `buf` holds the text and
/// spaces are replaced by `b` in place.
///
/// php-src's loop, byte by byte: in prose the next space is a few bytes
/// away, and a search for it would only add a dependent step per word.
/// Past the line's end, in a word longer than [`LONG_WORD`], the loop jumps
/// to the next break or space: in a run of other bytes only the first one
/// at or past the line's end acts (the ones after it repeat its write).
pub fn wordwrap_single_break(buf: &mut [u8], b: u8, width: i64) {
    // A line is never negative in length, so a negative width acts as 0.
    let width = usize::try_from(width).unwrap_or(0);
    let len = buf.len();
    let (mut laststart, mut lastspace) = (0usize, 0usize);
    let mut current = 0;
    while current < len {
        let c = buf[current];
        if c == b {
            laststart = current + 1;
            lastspace = current + 1;
        } else if c == b' ' {
            if current - laststart >= width {
                buf[current] = b;
                laststart = current + 1;
            }
            lastspace = current;
        } else if current - laststart >= width {
            if laststart != lastspace {
                buf[lastspace] = b;
                laststart = lastspace + 1;
            }
            // Past the line's end in a long word: the rest of it acts as
            // one byte.
            if current - lastspace > LONG_WORD {
                let from = current + 1;
                let p = find2(&buf[from..], b, b' ').map_or(len, |i| from + i);
                // The bytes from..p are neither.
                if laststart != lastspace && from.max(laststart.saturating_add(width)) < p {
                    buf[lastspace] = b;
                    laststart = lastspace + 1;
                }
                current = p;
                continue;
            }
        }
        current += 1;
    }
}

/// How long a word [`wordwrap_single_break`] reads byte by byte.
const LONG_WORD: usize = 16;

/// [`wordwrap`] streaming directly into `out` ([`ByteSink`]) with zero
/// intermediate `Vec<u8>`.
pub fn wordwrap_into<S: ByteSink>(
    text: &[u8],
    width: i64,
    brk: &[u8],
    cut: bool,
    out: &mut S,
) -> StdResult<()> {
    if text.is_empty() {
        return Ok(());
    }
    if brk.is_empty() {
        return Err(StdError::arg_value(
            "wordwrap",
            3,
            "break",
            "must not be empty",
        ));
    }
    if width == 0 && cut {
        return Err(StdError::arg_value(
            "wordwrap",
            4,
            "cut_long_words",
            "cannot be true when argument #2 ($width) is 0",
        ));
    }
    if width > 0 && text.len() <= to_usize(width) {
        out.init(text.len());
        out.push_slice(text);
        return Ok(());
    }
    let len = len_i64(text.len());
    let at = |i: i64| text[to_usize(i)];
    let blen = len_i64(brk.len());
    out.init(text.len() + text.len() / 8);
    let (mut laststart, mut lastspace) = (0i64, 0i64);
    let mut current = 0i64;
    while current < len {
        // php-src's loop, byte by byte, taken from one byte that starts
        // the break or is a space to the next: in between only the line
        // ends act, at the first byte at or past one.
        let p =
            find2(&text[to_usize(current)..], brk[0], b' ').map_or(len, |i| current + len_i64(i));
        loop {
            let t = current.max(laststart.saturating_add(width));
            if t >= p {
                break;
            }
            if cut && laststart >= lastspace {
                out.push_slice(&text[to_usize(laststart)..to_usize(t)]);
                out.push_slice(brk);
                laststart = t;
                lastspace = t;
            } else if laststart < lastspace {
                out.push_slice(&text[to_usize(laststart)..to_usize(lastspace)]);
                out.push_slice(brk);
                lastspace += 1;
                laststart = lastspace;
            } else {
                break;
            }
            current = t + 1;
        }
        current = p;
        if current >= len {
            break;
        }
        if at(current) == brk[0]
            && current + blen <= len
            && text[to_usize(current)..].starts_with(brk)
        {
            out.push_slice(&text[to_usize(laststart)..to_usize(current + blen)]);
            current += blen - 1;
            laststart = current + 1;
            lastspace = current + 1;
        } else if at(current) == b' ' {
            if current - laststart >= width {
                out.push_slice(&text[to_usize(laststart)..to_usize(current)]);
                out.push_slice(brk);
                laststart = current + 1;
            }
            lastspace = current;
        } else if current - laststart >= width && cut && laststart >= lastspace {
            out.push_slice(&text[to_usize(laststart)..to_usize(current)]);
            out.push_slice(brk);
            laststart = current;
            lastspace = current;
        } else if current - laststart >= width && laststart < lastspace {
            out.push_slice(&text[to_usize(laststart)..to_usize(lastspace)]);
            out.push_slice(brk);
            lastspace += 1;
            laststart = lastspace;
        }
        current += 1;
    }
    // php-src's loop ends with `current` at the length.
    let current = len;
    if laststart != current {
        out.push_slice(&text[to_usize(laststart)..to_usize(current)]);
    }
    Ok(())
}

/// Backs `wordwrap(string $string, int $width = 75, string $break = "\n",
/// bool $cut_long_words = false)`.
pub fn wordwrap(text: &[u8], width: i64, brk: &[u8], cut: bool) -> StdResult<Vec<u8>> {
    if text.is_empty() {
        return Ok(Vec::new());
    }
    if brk.is_empty() {
        return Err(StdError::arg_value(
            "wordwrap",
            3,
            "break",
            "must not be empty",
        ));
    }
    if width == 0 && cut {
        return Err(StdError::arg_value(
            "wordwrap",
            4,
            "cut_long_words",
            "cannot be true when argument #2 ($width) is 0",
        ));
    }
    if width > 0 && text.len() <= to_usize(width) {
        return Ok(text.to_vec());
    }
    if brk.len() == 1 && !cut {
        let mut out = text.to_vec();
        wordwrap_single_break(&mut out, brk[0], width);
        return Ok(out);
    }
    let mut out = Vec::new();
    wordwrap_into(text, width, brk, cut, &mut out)?;
    Ok(out)
}

/// [`chunk_split`] writing to `out`.
pub fn chunk_split_into<S: ByteSink>(
    s: &[u8],
    chunklen: i64,
    end: &[u8],
    out: &mut S,
) -> StdResult<()> {
    if chunklen <= 0 {
        return Err(StdError::arg_value(
            "chunk_split",
            2,
            "length",
            "must be greater than 0",
        ));
    }
    let chunklen = to_usize(chunklen);
    if chunklen > s.len() {
        out.init(s.len() + end.len());
        out.push_slice(s);
        out.push_slice(end);
        return Ok(());
    }
    out.init(s.len() + s.len().div_ceil(chunklen) * end.len());
    for chunk in s.chunks(chunklen) {
        out.push_slice(chunk);
        out.push_slice(end);
    }
    Ok(())
}

/// Backs `chunk_split(string $string, int $length = 76, string $separator
/// = "\r\n")`.
pub fn chunk_split(s: &[u8], chunklen: i64, end: &[u8]) -> StdResult<Vec<u8>> {
    let mut out = Vec::new();
    chunk_split_into(s, chunklen, end, &mut out)?;
    Ok(out)
}

/// [`nl2br`] writing to `out` for an `s` that holds a line break at `first`
/// (the caller has called `out.init`).
pub fn nl2br_from<S: ByteSink>(s: &[u8], first: usize, is_xhtml: bool, out: &mut S) {
    let tag: &[u8] = if is_xhtml { b"<br />" } else { b"<br>" };
    let mut pos = 0;
    let mut i = first;
    loop {
        out.push_slice(&s[pos..i]);
        out.push_slice(tag);
        let c = s[i];
        let next = s.get(i + 1).copied();
        if (c == b'\r' && next == Some(b'\n')) || (c == b'\n' && next == Some(b'\r')) {
            out.push_byte(c);
            i += 1;
        }
        out.push_byte(s[i]);
        pos = i + 1;
        match crate::search::find_any_byte2(&s[pos..], b'\n', b'\r') {
            Some(rel) => i = pos + rel,
            None => {
                out.push_slice(&s[pos..]);
                break;
            }
        }
    }
}

/// Backs `nl2br(string $string, bool $use_xhtml = true)`: inserts `<br />`
/// (or `<br>`) before every `\r\n`, `\n\r`, `\n` and `\r`.
pub fn nl2br(s: &[u8], is_xhtml: bool) -> Vec<u8> {
    let Some(first) = crate::search::find_any_byte2(s, b'\n', b'\r') else {
        return s.to_vec();
    };
    let breaks = s[first..]
        .iter()
        .filter(|&&c| c == b'\n' || c == b'\r')
        .count();
    let tag = if is_xhtml { 6 } else { 4 };
    let mut out = Vec::with_capacity(s.len() + breaks * tag);
    nl2br_from(s, first, is_xhtml, &mut out);
    out
}

/// Backs `strrev(string $string): string`.
pub fn strrev(s: &[u8]) -> Vec<u8> {
    s.iter().rev().copied().collect()
}

/// Backs `str_repeat(string $string, int $times): string`.
pub fn str_repeat(s: &[u8], times: i64) -> StdResult<Vec<u8>> {
    if times < 0 {
        return Err(StdError::arg_value(
            "str_repeat",
            2,
            "times",
            "must be greater than or equal to 0",
        ));
    }
    Ok(s.repeat(to_usize(times)))
}

/// Backs `str_split(string $string, int $length = 1): array`.
pub fn str_split(s: &[u8], length: i64) -> StdResult<Vec<Vec<u8>>> {
    if length <= 0 {
        return Err(StdError::arg_value(
            "str_split",
            2,
            "length",
            "must be greater than 0",
        ));
    }
    Ok(s.chunks(to_usize(length)).map(<[u8]>::to_vec).collect())
}

/// Builds the 256-byte translation table for 3-arg `strtr($string, $from, $to)`
/// using the first `min(from.len(), to.len())` bytes (later duplicates win).
/// Also returns `ascii_preserving`: `true` iff every effective replacement
/// (`xlat[b] != b`) maps an ASCII byte (`< 0x80`) to an ASCII byte (`< 0x80`),
/// so UTF-8 validity is preserved.
#[inline]
#[must_use]
pub fn strtr_build_table(from: &[u8], to: &[u8]) -> ([u8; 256], bool) {
    let n = from.len().min(to.len());
    let mut xlat: [u8; 256] = std::array::from_fn(|i| u8::try_from(i).unwrap_or(0));
    for (&from_b, &to_b) in from[..n].iter().zip(&to[..n]) {
        xlat[usize::from(from_b)] = to_b;
    }
    let mut ascii_preserving = true;
    for &from_b in &from[..n] {
        let to_b = xlat[usize::from(from_b)];
        if to_b != from_b && (from_b >= 0x80 || to_b >= 0x80) {
            ascii_preserving = false;
            break;
        }
    }
    (xlat, ascii_preserving)
}

/// First offset in `src` where `xlat[c] != c`, or `None` if no byte changes.
#[inline]
#[must_use]
pub fn strtr_first_change(src: &[u8], xlat: &[u8; 256]) -> Option<usize> {
    src.iter().position(|&c| xlat[usize::from(c)] != c)
}

/// Translates `buf[first..]` in place using `xlat` (zero allocation).
#[inline]
pub fn strtr_table_in_place_from(buf: &mut [u8], first: usize, xlat: &[u8; 256]) {
    for c in &mut buf[first..] {
        *c = xlat[usize::from(*c)];
    }
}

/// `strtr($string, $from, $to)` of strings (`PHP_FUNCTION(strtr)` and
/// `ZEND_FRAMELESS_FUNCTION(strtr, 3)`): the empty string for an empty
/// subject, else `php_strtr_ex()`, which returns the subject itself
/// (`zend_string_copy`) when no byte changes (no `$from` byte occurs, for
/// one byte; no byte translates to another, for more) and a new string
/// otherwise, written where it stays.
#[must_use]
pub fn strtr_chars(s: &ZStr, from: &[u8], to: &[u8]) -> ZStr {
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
        let Some(first) = crate::search::find_byte(src, from_byte) else {
            return s.clone();
        };
        // (Of a byte by itself a new string, too: `trlen == 1` allocates
        // one whenever `ch_from` occurs.)
        let preserve_utf8 = s.is_valid_utf8() && from_byte < 0x80 && to_byte < 0x80;
        return ZStr::fill_exact(src.len(), preserve_utf8, |out| {
            out.push(&src[..first]);
            out.push_mapped(&src[first..], |c| if c == from_byte { to_byte } else { c });
        });
    }
    let (xlat, ascii_ok) = strtr_build_table(from, to);
    let Some(first) = strtr_first_change(src, &xlat) else {
        return s.clone();
    };
    let preserve_utf8 = s.is_valid_utf8() && ascii_ok;
    ZStr::fill_exact(src.len(), preserve_utf8, |out| {
        out.push(&src[..first]);
        out.push_mapped(&src[first..], |c| xlat[usize::from(c)]);
    })
}

/// [`strtr_chars`] of a string nobody else has, written over it.
pub fn strtr_in_place(s: &mut ZStr, from: &[u8], to: &[u8]) {
    let was_utf8 = s.is_valid_utf8();
    let ascii_ok = match (from, to) {
        ([], _) | (_, []) => return,
        ([from_byte], [to_byte, ..]) | ([from_byte, ..], [to_byte]) => {
            let Some(first) = crate::search::find_byte(s.as_bytes(), *from_byte) else {
                return;
            };
            for c in &mut s.make_mut()[first..] {
                *c = if *c == *from_byte { *to_byte } else { *c };
            }
            *from_byte < 0x80 && *to_byte < 0x80
        }
        _ => {
            let (xlat, ascii_ok) = strtr_build_table(from, to);
            let Some(first) = strtr_first_change(s.as_bytes(), &xlat) else {
                return;
            };
            strtr_table_in_place_from(s.make_mut(), first, &xlat);
            ascii_ok
        }
    };
    if was_utf8 && ascii_ok && !s.is_valid_utf8() {
        s.mark_valid_utf8();
    }
}

/// Backs the two-argument form `strtr(string $string, array $replace_pairs)`
/// (`php_strtr_array()`): at each position the longest matching key is
/// replaced, and replaced text is never rescanned.
///
/// Integer keys become their decimal string before calling. Pass the pairs
/// in array order. Empty keys push `strtr(): Ignoring replacement of empty string`.
pub fn strtr_pairs<K: AsRef<[u8]>, V: AsRef<[u8]>>(
    s: &[u8],
    pairs: &[(K, V)],
    notices: &mut Notices,
) -> Vec<u8> {
    let result = strtr_pairs_with(s, pairs, notices, |_, v, _, _| {
        Ok::<_, std::convert::Infallible>(v.as_ref())
    });
    match result {
        Ok(out) => out,
        Err(e) => match e {},
    }
}

/// Translates pairs with PHP-order replacement conversion: a single pair
/// is converted eagerly, while multiple pairs convert only on each match.
/// Pending notices are passed to the converter so it can emit them before
/// conversion side effects. The final argument is the output buffer's
/// capacity, for allocation checks before appending the replacement.
///
/// # Errors
///
/// Propagates replacement conversion errors.
pub fn strtr_pairs_with<'a, K: AsRef<[u8]>, V, R: AsRef<[u8]>, E>(
    s: &[u8],
    pairs: &'a [(K, V)],
    notices: &mut Notices,
    mut convert: impl FnMut(&[u8], &'a V, &mut Notices, usize) -> Result<R, E>,
) -> Result<Vec<u8>, E> {
    if s.is_empty() || pairs.is_empty() {
        return Ok(s.to_vec());
    }
    if let [(k, v)] = pairs {
        let k = k.as_ref();
        let v = convert(k, v, notices, 0)?;
        if k.is_empty() {
            notices.push(Notice::warning(
                "strtr",
                "Ignoring replacement of empty string",
            ));
            return Ok(s.to_vec());
        }
        return Ok(replace_all(s, k, v.as_ref(), false).0);
    }
    let mut keys = StrtrKeys::new();
    let mut map: std::collections::HashMap<&[u8], &V> = std::collections::HashMap::new();
    for (k, v) in pairs {
        let k = k.as_ref();
        if !keys.add(k, s.len()) {
            if k.is_empty() {
                notices.push(Notice::warning(
                    "strtr",
                    "Ignoring replacement of empty string",
                ));
            }
            continue;
        }
        map.insert(k, v);
    }
    let out = strtr_scan_with(
        s,
        &keys,
        |k| map.get(k).copied(),
        |k, v, capacity| convert(k, v, notices, capacity),
    )?;
    Ok(out.unwrap_or_else(|| s.to_vec()))
}

/// The keys of a `strtr()` array, as `php_strtr_array_ex()` sums them up
/// before its scan: the shortest and longest key and which bytes start
/// one (keys longer than the subject are left out).
#[derive(Debug, Clone)]
pub struct StrtrKeys {
    /// The lengths keys have, longest first (php-src's `num_bitset`): only
    /// those are looked up, not every length between the extremes.
    lengths: Vec<usize>,
    first: [bool; 256],
}

impl Default for StrtrKeys {
    fn default() -> Self {
        Self::new()
    }
}

impl StrtrKeys {
    /// No keys yet.
    #[must_use]
    pub fn new() -> Self {
        Self {
            lengths: Vec::new(),
            first: [false; 256],
        }
    }

    /// Takes `key` into account for a subject of `slen` bytes; `false`
    /// when it is left out: empty (the caller warns `Ignoring replacement
    /// of empty string`) or longer than the subject.
    pub fn add(&mut self, key: &[u8], slen: usize) -> bool {
        let Some(&c) = key.first() else {
            return false;
        };
        if key.len() > slen {
            return false;
        }
        if let Err(at) = self.lengths.binary_search_by(|l| key.len().cmp(l)) {
            self.lengths.insert(at, key.len());
        }
        self.first[usize::from(c)] = true;
        true
    }
}

/// `php_strtr_array_ex()`'s scan of `s` with the keys summed up in `keys`:
/// at each position whose byte starts a key, the longest candidate
/// `lookup` finds is replaced by what `convert` makes of its value (called
/// with the key, the value and the output's capacity so far), and
/// replaced text is never rescanned. `Ok(None)` when nothing was replaced
/// (php-src then returns the subject itself, `RETURN_STR_COPY`).
///
/// # Errors
///
/// Propagates replacement conversion errors.
pub fn strtr_scan_with<'a, V: ?Sized + 'a, R: AsRef<[u8]>, E>(
    s: &[u8],
    keys: &StrtrKeys,
    mut lookup: impl FnMut(&[u8]) -> Option<&'a V>,
    mut convert: impl FnMut(&[u8], &'a V, usize) -> Result<R, E>,
) -> Result<Option<Vec<u8>>, E> {
    let Some(&minlen) = keys.lengths.last() else {
        return Ok(None);
    };
    let mut out: Option<Vec<u8>> = None;
    let mut pos = 0;
    let mut old_pos = 0;
    while pos + minlen <= s.len() {
        if keys.first[usize::from(s[pos])] {
            let left = s.len() - pos;
            for &len in keys.lengths.iter().skip_while(|&&len| len > left) {
                let key = &s[pos..pos + len];
                if let Some(v) = lookup(key) {
                    let buf = out.get_or_insert_with(|| Vec::with_capacity(s.len()));
                    let rep = convert(key, v, buf.capacity())?;
                    buf.extend_from_slice(&s[old_pos..pos]);
                    buf.extend_from_slice(rep.as_ref());
                    old_pos = pos + len;
                    pos = old_pos - 1;
                    break;
                }
            }
        }
        pos += 1;
    }
    if let Some(buf) = &mut out {
        buf.extend_from_slice(&s[old_pos..]);
    }
    Ok(out)
}

/// Like [`strtr_scan_with`], streaming translated bytes directly into `out`
/// ([`ByteSink`]) with zero intermediate `Vec<u8>`. Returns `Ok(true)` when at
/// least one replacement was written to `out`, or `Ok(false)` (leaving `out`
/// untouched) when nothing matched (`RETURN_STR_COPY`).
///
/// # Errors
///
/// Propagates replacement conversion errors.
pub fn strtr_scan_into<'a, V: ?Sized + 'a, R: AsRef<[u8]>, S: ByteSink, E>(
    s: &[u8],
    keys: &StrtrKeys,
    out: &mut S,
    mut lookup: impl FnMut(&[u8]) -> Option<&'a V>,
    mut convert: impl FnMut(&[u8], &'a V) -> Result<R, E>,
) -> Result<bool, E> {
    let Some(&minlen) = keys.lengths.last() else {
        return Ok(false);
    };
    let mut started = false;
    let mut pos = 0;
    let mut old_pos = 0;
    while pos + minlen <= s.len() {
        if keys.first[usize::from(s[pos])] {
            let left = s.len() - pos;
            for &len in keys.lengths.iter().skip_while(|&&len| len > left) {
                let key = &s[pos..pos + len];
                if let Some(v) = lookup(key) {
                    let rep = convert(key, v)?;
                    if !started {
                        out.init(s.len());
                        started = true;
                    }
                    out.push_slice(&s[old_pos..pos]);
                    out.push_slice(rep.as_ref());
                    old_pos = pos + len;
                    pos = old_pos - 1;
                    break;
                }
            }
        }
        pos += 1;
    }
    if started {
        out.push_slice(&s[old_pos..]);
    }
    Ok(started)
}

/// Lowercased, NUL-truncated allowed-tags buffer for `strip_tags`, keeping
/// small tag lists (`<= 256` bytes) on the stack without a heap allocation.
enum StripTagsAllow {
    None,
    Stack([u8; 256], usize),
    Heap(Vec<u8>),
}

impl StripTagsAllow {
    fn new(allow: Option<&[u8]>) -> Self {
        let Some(raw) = allow else {
            return Self::None;
        };
        let trimmed = crate::search::find_byte(raw, 0).map_or(raw, |n| &raw[..n]);
        if trimmed.len() <= 256 {
            let mut buf = [0u8; 256];
            for (dst, &src) in buf[..trimmed.len()].iter_mut().zip(trimmed) {
                *dst = src.to_ascii_lowercase();
            }
            Self::Stack(buf, trimmed.len())
        } else {
            Self::Heap(trimmed.to_ascii_lowercase())
        }
    }

    #[inline]
    fn as_slice(&self) -> Option<&[u8]> {
        match self {
            Self::None => None,
            Self::Stack(buf, len) => Some(&buf[..*len]),
            Self::Heap(v) => Some(v.as_slice()),
        }
    }
}

/// C-locale `isspace()` used by `php_strip_tags_ex()`.
#[inline]
fn is_strip_space(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')
}

/// `php_tag_find()` with stack normalization for tags up to 62 bytes.
fn strip_tags_tag_find(tag: &[u8], set: &[u8]) -> bool {
    if tag.is_empty() {
        return false;
    }
    let at = |idx: usize| tag.get(idx).copied().unwrap_or(0).to_ascii_lowercase();
    let mut stack = [0u8; 64];
    let mut stack_len = 0usize;
    let mut heap: Vec<u8> = Vec::new();
    let use_stack = tag.len() + 2 <= stack.len();
    if !use_stack {
        heap.reserve(tag.len() + 1);
    }
    let mut push_norm = |ch: u8| {
        if use_stack {
            stack[stack_len] = ch;
            stack_len += 1;
        } else {
            heap.push(ch);
        }
    };
    let mut state = 0u8;
    let mut idx = 0usize;
    loop {
        let ch = at(idx);
        match ch {
            b'<' => push_norm(ch),
            b'>' => break,
            _ => {
                if is_strip_space(ch) {
                    if state == 1 {
                        break;
                    }
                } else {
                    if state == 0 {
                        state = 1;
                    }
                    let prev = if idx == 0 { 0 } else { tag[idx - 1] };
                    if ch != b'/' || (prev != b'<' && at(idx + 1) != b'>') {
                        push_norm(ch);
                    }
                }
            }
        }
        idx += 1;
        if idx > tag.len() {
            break;
        }
    }
    push_norm(b'>');
    let norm = if use_stack {
        &stack[..stack_len]
    } else {
        &heap[..]
    };
    crate::search::memnstr(set, norm).is_some()
}

/// In-place `php_strip_tags_ex(..., allow_tag_spaces = false)` mutating `buf`
/// directly with zero output allocation and returning the new byte length
/// (`<= buf.len()`).
///
/// Invariant: writes only occur in state 0 or when leaving state 1 back to
/// state 0, and always satisfy `out_pos <= tag_start <= pos`, so every
/// lookback inside states 1..=4 (`buf[pos - 1]`, `buf[pos - 2]`,
/// `buf[pos - 4..pos]`, `buf[pos - 6..pos]`) either lies strictly at or after
/// `tag_start` (unmodified) or contains the unmodified `buf[tag_start] == '<'`
/// (which cannot match `"<?xm"` at a shifted offset or `"doctyp"`).
#[allow(clippy::too_many_lines, clippy::collapsible_match)]
pub fn strip_tags_in_place(buf: &mut [u8], allowed_tags: Option<&[u8]>) -> usize {
    let allow = StripTagsAllow::new(allowed_tags);
    let allow_slice = allow.as_slice();
    let end = buf.len();
    let mut tbuf: Vec<u8> = Vec::new();
    let mut last_ch = 0u8;
    let mut br: i32 = 0;
    let mut depth: i32 = 0;
    let mut in_q = 0u8;
    let mut is_xml = false;
    let mut state = 0u8;
    let mut pos = 0usize;
    let mut out_pos = 0usize;

    while pos < end {
        if state == 0 && depth == 0 {
            let next =
                crate::search::find_any_byte2(&buf[pos..], b'<', 0).map_or(end, |rel| pos + rel);
            if next > pos {
                if out_pos != pos {
                    buf.copy_within(pos..next, out_pos);
                }
                out_pos += next - pos;
                pos = next;
                if pos >= end {
                    break;
                }
            }
            if buf[pos] == b'<' {
                let after = buf.get(pos + 1).copied().unwrap_or(0);
                if is_strip_space(after) {
                    buf[out_pos] = b'<';
                    out_pos += 1;
                } else {
                    last_ch = b'<';
                    state = 1;
                    if allow_slice.is_some() {
                        tbuf.push(b'<');
                    }
                }
            }
            pos += 1;
            continue;
        }
        let ch = buf[pos];
        match state {
            0 => match ch {
                0 => {}
                b'<' => {
                    if in_q == 0 {
                        if is_strip_space(buf.get(pos + 1).copied().unwrap_or(0)) {
                            buf[out_pos] = ch;
                            out_pos += 1;
                        } else {
                            last_ch = b'<';
                            state = 1;
                            if allow_slice.is_some() {
                                tbuf.push(b'<');
                            }
                        }
                    }
                }
                b'>' => {
                    if depth != 0 {
                        depth -= 1;
                    } else if in_q == 0 {
                        buf[out_pos] = ch;
                        out_pos += 1;
                    }
                }
                _ => {
                    buf[out_pos] = ch;
                    out_pos += 1;
                }
            },
            1 => {
                let mut reg_char = false;
                match ch {
                    0 => {}
                    b'<' => {
                        if in_q == 0 {
                            if is_strip_space(buf.get(pos + 1).copied().unwrap_or(0)) {
                                reg_char = true;
                            } else {
                                depth += 1;
                            }
                        }
                    }
                    b'>' => {
                        if depth != 0 {
                            depth -= 1;
                        } else if in_q == 0 {
                            last_ch = b'>';
                            if !(is_xml && pos >= 1 && buf[pos - 1] == b'-') {
                                in_q = 0;
                                state = 0;
                                is_xml = false;
                                if let Some(set) = allow_slice {
                                    tbuf.push(b'>');
                                    if strip_tags_tag_find(&tbuf, set) {
                                        buf[out_pos..out_pos + tbuf.len()].copy_from_slice(&tbuf);
                                        out_pos += tbuf.len();
                                    }
                                    tbuf.clear();
                                }
                            }
                        }
                    }
                    b'"' | b'\'' => {
                        if pos != 0 && (in_q == 0 || ch == in_q) {
                            in_q = if in_q != 0 { 0 } else { ch };
                        }
                        reg_char = true;
                    }
                    b'!' => {
                        if pos >= 1 && buf[pos - 1] == b'<' {
                            state = 3;
                            last_ch = ch;
                        } else {
                            reg_char = true;
                        }
                    }
                    b'?' => {
                        if pos >= 1 && buf[pos - 1] == b'<' {
                            br = 0;
                            state = 2;
                        } else {
                            reg_char = true;
                        }
                    }
                    _ => reg_char = true,
                }
                if reg_char && allow_slice.is_some() {
                    tbuf.push(ch);
                }
            }
            2 => match ch {
                b'(' => {
                    if last_ch != b'"' && last_ch != b'\'' {
                        last_ch = b'(';
                        br += 1;
                    }
                }
                b')' => {
                    if last_ch != b'"' && last_ch != b'\'' {
                        last_ch = b')';
                        br -= 1;
                    }
                }
                b'>' => {
                    if depth != 0 {
                        depth -= 1;
                    } else if in_q == 0
                        && br == 0
                        && pos >= 1
                        && last_ch != b'"'
                        && buf[pos - 1] == b'?'
                    {
                        in_q = 0;
                        state = 0;
                        tbuf.clear();
                    }
                }
                b'"' | b'\'' => {
                    if pos >= 1 && buf[pos - 1] != b'\\' {
                        if last_ch == ch {
                            last_ch = 0;
                        } else if last_ch != b'\\' {
                            last_ch = ch;
                        }
                        if pos != 0 && (in_q == 0 || ch == in_q) {
                            in_q = if in_q != 0 { 0 } else { ch };
                        }
                    }
                }
                b'l' | b'L' => {
                    if pos > 4
                        && matches!(buf[pos - 1], b'm' | b'M')
                        && matches!(buf[pos - 2], b'x' | b'X')
                        && buf[pos - 3] == b'?'
                        && buf[pos - 4] == b'<'
                    {
                        state = 1;
                        is_xml = true;
                    }
                }
                _ => {}
            },
            3 => match ch {
                b'>' => {
                    if depth != 0 {
                        depth -= 1;
                    } else if in_q == 0 {
                        in_q = 0;
                        state = 0;
                        tbuf.clear();
                    }
                }
                b'"' | b'\'' => {
                    if pos != 0 && buf[pos - 1] != b'\\' && (in_q == 0 || ch == in_q) {
                        in_q = if in_q != 0 { 0 } else { ch };
                    }
                }
                b'-' => {
                    if pos >= 2 && buf[pos - 1] == b'-' && buf[pos - 2] == b'!' {
                        state = 4;
                    }
                }
                b'E' | b'e' => {
                    if pos > 6 && buf[pos - 6..pos].eq_ignore_ascii_case(b"doctyp") {
                        state = 1;
                    }
                }
                _ => {}
            },
            _ => {
                if ch == b'>'
                    && in_q == 0
                    && pos >= 2
                    && buf[pos - 1] == b'-'
                    && buf[pos - 2] == b'-'
                {
                    in_q = 0;
                    state = 0;
                    tbuf.clear();
                }
            }
        }
        pos += 1;
    }
    out_pos
}

/// Streams `php_strip_tags_ex(..., allow_tag_spaces = false)` directly into
/// `out` ([`ByteSink`]) with zero intermediate `Vec<u8>`.
#[allow(clippy::too_many_lines, clippy::collapsible_match)]
pub fn strip_tags_into_sink<S: ByteSink>(buf: &[u8], allowed_tags: Option<&[u8]>, out: &mut S) {
    let allow = StripTagsAllow::new(allowed_tags);
    let allow_slice = allow.as_slice();
    let end = buf.len();
    let mut inited = false;
    let mut tbuf: Vec<u8> = Vec::new();
    let mut last_ch = 0u8;
    let mut br: i32 = 0;
    let mut depth: i32 = 0;
    let mut in_q = 0u8;
    let mut is_xml = false;
    let mut state = 0u8;
    let mut pos = 0usize;

    while pos < end {
        if state == 0 && depth == 0 {
            let next =
                crate::search::find_any_byte2(&buf[pos..], b'<', 0).map_or(end, |rel| pos + rel);
            if next > pos {
                if !inited {
                    out.init(end);
                    inited = true;
                }
                out.push_slice(&buf[pos..next]);
                pos = next;
                if pos >= end {
                    break;
                }
            }
            if buf[pos] == b'<' {
                let after = buf.get(pos + 1).copied().unwrap_or(0);
                if is_strip_space(after) {
                    if !inited {
                        out.init(end);
                        inited = true;
                    }
                    out.push_byte(b'<');
                } else {
                    last_ch = b'<';
                    state = 1;
                    if allow_slice.is_some() {
                        tbuf.push(b'<');
                    }
                }
            }
            pos += 1;
            continue;
        }
        let ch = buf[pos];
        match state {
            0 => match ch {
                0 => {}
                b'<' => {
                    if in_q == 0 {
                        if is_strip_space(buf.get(pos + 1).copied().unwrap_or(0)) {
                            if !inited {
                                out.init(end);
                                inited = true;
                            }
                            out.push_byte(ch);
                        } else {
                            last_ch = b'<';
                            state = 1;
                            if allow_slice.is_some() {
                                tbuf.push(b'<');
                            }
                        }
                    }
                }
                b'>' => {
                    if depth != 0 {
                        depth -= 1;
                    } else if in_q == 0 {
                        if !inited {
                            out.init(end);
                            inited = true;
                        }
                        out.push_byte(ch);
                    }
                }
                _ => {
                    if !inited {
                        out.init(end);
                        inited = true;
                    }
                    out.push_byte(ch);
                }
            },
            1 => {
                let mut reg_char = false;
                match ch {
                    0 => {}
                    b'<' => {
                        if in_q == 0 {
                            if is_strip_space(buf.get(pos + 1).copied().unwrap_or(0)) {
                                reg_char = true;
                            } else {
                                depth += 1;
                            }
                        }
                    }
                    b'>' => {
                        if depth != 0 {
                            depth -= 1;
                        } else if in_q == 0 {
                            last_ch = b'>';
                            if !(is_xml && pos >= 1 && buf[pos - 1] == b'-') {
                                in_q = 0;
                                state = 0;
                                is_xml = false;
                                if let Some(set) = allow_slice {
                                    tbuf.push(b'>');
                                    if strip_tags_tag_find(&tbuf, set) {
                                        if !inited {
                                            out.init(end);
                                            inited = true;
                                        }
                                        out.push_slice(&tbuf);
                                    }
                                    tbuf.clear();
                                }
                            }
                        }
                    }
                    b'"' | b'\'' => {
                        if pos != 0 && (in_q == 0 || ch == in_q) {
                            in_q = if in_q != 0 { 0 } else { ch };
                        }
                        reg_char = true;
                    }
                    b'!' => {
                        if pos >= 1 && buf[pos - 1] == b'<' {
                            state = 3;
                            last_ch = ch;
                        } else {
                            reg_char = true;
                        }
                    }
                    b'?' => {
                        if pos >= 1 && buf[pos - 1] == b'<' {
                            br = 0;
                            state = 2;
                        } else {
                            reg_char = true;
                        }
                    }
                    _ => reg_char = true,
                }
                if reg_char && allow_slice.is_some() {
                    tbuf.push(ch);
                }
            }
            2 => match ch {
                b'(' => {
                    if last_ch != b'"' && last_ch != b'\'' {
                        last_ch = b'(';
                        br += 1;
                    }
                }
                b')' => {
                    if last_ch != b'"' && last_ch != b'\'' {
                        last_ch = b')';
                        br -= 1;
                    }
                }
                b'>' => {
                    if depth != 0 {
                        depth -= 1;
                    } else if in_q == 0
                        && br == 0
                        && pos >= 1
                        && last_ch != b'"'
                        && buf[pos - 1] == b'?'
                    {
                        in_q = 0;
                        state = 0;
                        tbuf.clear();
                    }
                }
                b'"' | b'\'' => {
                    if pos >= 1 && buf[pos - 1] != b'\\' {
                        if last_ch == ch {
                            last_ch = 0;
                        } else if last_ch != b'\\' {
                            last_ch = ch;
                        }
                        if pos != 0 && (in_q == 0 || ch == in_q) {
                            in_q = if in_q != 0 { 0 } else { ch };
                        }
                    }
                }
                b'l' | b'L' => {
                    if pos > 4
                        && matches!(buf[pos - 1], b'm' | b'M')
                        && matches!(buf[pos - 2], b'x' | b'X')
                        && buf[pos - 3] == b'?'
                        && buf[pos - 4] == b'<'
                    {
                        state = 1;
                        is_xml = true;
                    }
                }
                _ => {}
            },
            3 => match ch {
                b'>' => {
                    if depth != 0 {
                        depth -= 1;
                    } else if in_q == 0 {
                        in_q = 0;
                        state = 0;
                        tbuf.clear();
                    }
                }
                b'"' | b'\'' => {
                    if pos != 0 && buf[pos - 1] != b'\\' && (in_q == 0 || ch == in_q) {
                        in_q = if in_q != 0 { 0 } else { ch };
                    }
                }
                b'-' => {
                    if pos >= 2 && buf[pos - 1] == b'-' && buf[pos - 2] == b'!' {
                        state = 4;
                    }
                }
                b'E' | b'e' => {
                    if pos > 6 && buf[pos - 6..pos].eq_ignore_ascii_case(b"doctyp") {
                        state = 1;
                    }
                }
                _ => {}
            },
            _ => {
                if ch == b'>'
                    && in_q == 0
                    && pos >= 2
                    && buf[pos - 1] == b'-'
                    && buf[pos - 2] == b'-'
                {
                    in_q = 0;
                    state = 0;
                    tbuf.clear();
                }
            }
        }
        pos += 1;
    }
}

/// Replaces every non-overlapping occurrence of `needle` (non-empty) in
/// `haystack`, left to right; returns the result and the replacement count.
/// Case-insensitive matching is ASCII-only.
fn replace_all(haystack: &[u8], needle: &[u8], rep: &[u8], ci: bool) -> (Vec<u8>, i64) {
    let lowered;
    let folded;
    let (hay, needle) = if ci {
        // `php_str_to_str_i_ex()`: both in lower case, once.
        lowered = haystack.to_ascii_lowercase();
        folded = needle.to_ascii_lowercase();
        (&lowered[..], &folded[..])
    } else {
        (haystack, needle)
    };
    let (mut out, mut count, mut from) = (Vec::new(), 0, 0);
    for_each_match(hay, needle, |at| {
        if count == 0 {
            out.reserve(haystack.len());
        }
        out.extend_from_slice(&haystack[from..at]);
        out.extend_from_slice(rep);
        from = at + needle.len();
        count += 1;
    });
    if count == 0 {
        return (haystack.to_vec(), 0);
    }
    out.extend_from_slice(&haystack[from..]);
    (out, count)
}

/// The `$search`/`$replace` argument of `str_replace()`: a single string or
/// the (already `zval_get_string`-converted) values of an array.
#[derive(Debug)]
pub enum ReplaceArg<'a, T: AsRef<[u8]>> {
    /// A string argument.
    One(&'a [u8]),
    /// An array argument (values in order).
    Many(&'a [T]),
}

impl<T: AsRef<[u8]>> Clone for ReplaceArg<'_, T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T: AsRef<[u8]>> Copy for ReplaceArg<'_, T> {}

/// `php_str_replace_in_subject()`; backs `str_replace()` (`ci = false`)
/// and `str_ireplace()` (`ci = true`) for one subject string.  Returns the
/// new subject and the number of replacements (for `&$count`).
///
/// With an array `search`, each search string is applied in turn to the
/// result of the previous one, paired with the replacement at the same
/// position (missing replacements are empty); empty search strings are
/// skipped.  A string `search` with an array `replace` is a `TypeError`.
/// The VM applies this to each element of an array `$subject`.
pub fn str_replace<T: AsRef<[u8]>, U: AsRef<[u8]>>(
    subject: &[u8],
    search: ReplaceArg<'_, T>,
    replace: ReplaceArg<'_, U>,
    ci: bool,
) -> StdResult<(Vec<u8>, i64)> {
    let func = if ci { "str_ireplace" } else { "str_replace" };
    match search {
        ReplaceArg::One(needle) => {
            let ReplaceArg::One(rep) = replace else {
                return Err(StdError::arg_type(
                    func,
                    2,
                    "replace",
                    "must be of type string when argument #1 ($search) is a string",
                ));
            };
            if subject.is_empty() || needle.is_empty() {
                return Ok((subject.to_vec(), 0));
            }
            Ok(replace_all(subject, needle, rep, ci))
        }
        ReplaceArg::Many(needles) => {
            let mut cur = subject.to_vec();
            let mut total = 0;
            if cur.is_empty() {
                return Ok((cur, 0));
            }
            for (i, needle) in needles.iter().enumerate() {
                let needle = needle.as_ref();
                let rep: &[u8] = match replace {
                    ReplaceArg::One(r) => r,
                    ReplaceArg::Many(rs) => rs.get(i).map_or(&[][..], AsRef::as_ref),
                };
                if needle.is_empty() {
                    continue;
                }
                let (next, n) = replace_all(&cur, needle, rep, ci);
                total += n;
                cur = next;
                if cur.is_empty() {
                    break;
                }
            }
            Ok((cur, total))
        }
    }
}

/// Backs `str_rot13(string $string): string`.
/// In-place ROT13 transformation on `buf` (ASCII letters rotated by 13).
#[inline]
pub fn str_rot13_in_place(buf: &mut [u8]) {
    for c in buf {
        *c = match *c {
            b'a'..=b'm' | b'A'..=b'M' => *c + 13,
            b'n'..=b'z' | b'N'..=b'Z' => *c - 13,
            _ => *c,
        };
    }
}

/// Backs `str_rot13(string $string): string`.
pub fn str_rot13(s: &[u8]) -> Vec<u8> {
    let mut out = s.to_vec();
    str_rot13_in_place(&mut out);
    out
}

/// Backs `chr(int $codepoint): string` (the result is one byte,
/// `codepoint mod 256`).  Since PHP 8.5 an out-of-range value emits an
/// `E_DEPRECATED`.
pub fn chr(c: i64, notices: &mut Notices) -> u8 {
    if !(0..=255).contains(&c) {
        notices.push(Notice::deprecated(
            "chr",
            "Providing a value not in-between 0 and 255 is deprecated, this is because a byte value must be in the [0, 255] interval. The value used will be constrained using % 256",
        ));
    }
    u8::try_from(c & 0xff).unwrap_or(0)
}

/// Backs `ord(string $character): int`: the first byte (0 for `""`).
/// Since PHP 8.5 a string that is not exactly one byte emits an
/// `E_DEPRECATED`.
pub fn ord(s: &[u8], notices: &mut Notices) -> i64 {
    match s.len() {
        1 => {}
        0 => notices.push(Notice::deprecated(
            "ord",
            "Providing an empty string is deprecated",
        )),
        _ => notices.push(Notice::deprecated(
            "ord",
            "Providing a string that is not one byte long is deprecated. Use ord($str[0]) instead",
        )),
    }
    i64::from(s.first().copied().unwrap_or(0))
}

/// Backs `bin2hex(string $string): string` (lower-case hex).
pub fn bin2hex(s: &[u8]) -> Vec<u8> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = Vec::with_capacity(s.len() * 2);
    for &b in s {
        out.push(HEX[usize::from(b >> 4)]);
        out.push(HEX[usize::from(b & 15)]);
    }
    out
}

/// Backs `hex2bin(string $string): string|false`.  `None` means `false`
/// (after pushing the warning PHP emits).
pub fn hex2bin(s: &[u8], notices: &mut Notices) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 {
        notices.push(Notice::warning(
            "hex2bin",
            "Hexadecimal input string must have an even length",
        ));
        return None;
    }
    let digit = |c: u8| char::from(c).to_digit(16);
    let mut out = Vec::with_capacity(s.len() / 2);
    for pair in s.chunks_exact(2) {
        if let (Some(h), Some(l)) = (digit(pair[0]), digit(pair[1])) {
            out.push(u8::try_from(h * 16 + l).unwrap_or(0));
        } else {
            notices.push(Notice::warning(
                "hex2bin",
                "Input string must be hexadecimal string",
            ));
            return None;
        }
    }
    Some(out)
}

/// `php_utf8_encode()`; backs the (deprecated) `utf8_encode()`: Latin-1 →
/// UTF-8.  The `Function utf8_encode() is deprecated` diagnostic comes from
/// the function's `#[\Deprecated]` attribute and is emitted by the VM.
pub fn utf8_encode(s: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len() * 2);
    for &c in s {
        if c < 0x80 {
            out.push(c);
        } else {
            out.push(0xc0 | (c >> 6));
            out.push(0x80 | (c & 0x3f));
        }
    }
    out
}

/// `php_utf8_decode()`; backs the (deprecated) `utf8_decode()`: UTF-8 →
/// Latin-1, with `?` for invalid sequences and code points above U+00FF.
pub fn utf8_decode(s: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    let mut pos = 0;
    while pos < s.len() {
        let (c, next) = crate::html::next_utf8_char(s, pos);
        pos = next;
        out.push(c.and_then(|c| u8::try_from(c).ok()).unwrap_or(b'?'));
    }
    out
}

fn check_alnum(func: &'static str, s: &[u8]) -> StdResult<()> {
    if s.is_empty() {
        return Err(StdError::arg_value(func, 1, "string", "must not be empty"));
    }
    if !s.iter().all(u8::is_ascii_alphanumeric) {
        return Err(StdError::arg_value(
            func,
            1,
            "string",
            "must be composed only of alphanumeric ASCII characters",
        ));
    }
    Ok(())
}

/// Backs `str_increment(string $string): string` (PHP ≥ 8.3).
pub fn str_increment(s: &[u8]) -> StdResult<Vec<u8>> {
    check_alnum("str_increment", s)?;
    let mut out = s.to_vec();
    let mut pos = out.len();
    let mut carry = true;
    while carry && pos > 0 {
        pos -= 1;
        let c = out[pos];
        match c {
            b'z' | b'Z' => {
                out[pos] = c - 25;
            }
            b'9' => out[pos] = b'0',
            _ => {
                out[pos] = c + 1;
                carry = false;
            }
        }
    }
    if carry {
        let lead = if out[0] == b'0' { b'1' } else { out[0] };
        out.insert(0, lead);
    }
    Ok(out)
}

/// Backs `str_decrement(string $string): string` (PHP ≥ 8.3).
pub fn str_decrement(s: &[u8]) -> StdResult<Vec<u8>> {
    check_alnum("str_decrement", s)?;
    let out_of_range = || {
        StdError::arg_value(
            "str_decrement",
            1,
            "string",
            &format!(
                "\"{}\" is out of decrement range",
                String::from_utf8_lossy(s)
            ),
        )
    };
    if s[0] == b'0' {
        return Err(out_of_range());
    }
    let mut out = s.to_vec();
    let mut pos = out.len();
    let mut carry = true;
    while carry && pos > 0 {
        pos -= 1;
        let c = out[pos];
        match c {
            b'a' | b'A' => out[pos] = c + 25,
            b'0' => out[pos] = b'9',
            _ => {
                out[pos] = c - 1;
                carry = false;
            }
        }
    }
    if carry || (out[0] == b'0' && out.len() > 1) {
        if out.len() == 1 {
            return Err(out_of_range());
        }
        out.remove(0);
    }
    Ok(out)
}

fn is_heb(c: u8) -> bool {
    (224..=250).contains(&c)
}
fn is_blank(c: u8) -> bool {
    c == b' ' || c == b'\t'
}
fn is_newline(c: u8) -> bool {
    c == b'\n' || c == b'\r'
}

/// Backs `hebrev(string $string, int $max_chars_per_line = 0)`: converts
/// logical Hebrew text (ISO-8859-8) to visual order.
#[allow(clippy::too_many_lines)]
pub fn hebrev(s: &[u8], max_chars: i64) -> Vec<u8> {
    let n = s.len();
    if n == 0 {
        return Vec::new();
    }
    // The C code may read the terminating NUL one past the end.
    let at = |i: usize| s.get(i).copied().unwrap_or(0);
    let mut heb = vec![0u8; n];
    let mut target = n; // index one past the next write position (writes go backwards)
    let (mut block_start, mut block_end) = (0usize, 0usize);
    let mut tmp = 0usize;
    let mut hebrew_block = is_heb(at(0));
    loop {
        if hebrew_block {
            while (is_heb(at(tmp + 1))
                || is_blank(at(tmp + 1))
                || at(tmp + 1).is_ascii_punctuation()
                || at(tmp + 1) == b'\n')
                && block_end < n - 1
            {
                tmp += 1;
                block_end += 1;
            }
            for i in block_start + 1..=block_end + 1 {
                let c = match s[i - 1] {
                    b'(' => b')',
                    b')' => b'(',
                    b'[' => b']',
                    b']' => b'[',
                    b'{' => b'}',
                    b'}' => b'{',
                    b'<' => b'>',
                    b'>' => b'<',
                    b'\\' => b'/',
                    b'/' => b'\\',
                    c => c,
                };
                target -= 1;
                heb[target] = c;
            }
            hebrew_block = false;
        } else {
            while !is_heb(at(tmp + 1)) && at(tmp + 1) != b'\n' && block_end < n - 1 {
                tmp += 1;
                block_end += 1;
            }
            while (is_blank(at(tmp)) || at(tmp).is_ascii_punctuation())
                && at(tmp) != b'/'
                && at(tmp) != b'-'
                && block_end > block_start
            {
                tmp -= 1;
                block_end -= 1;
            }
            for i in (block_start + 1..=block_end + 1).rev() {
                target -= 1;
                heb[target] = s[i - 1];
            }
            hebrew_block = true;
        }
        block_start = block_end + 1;
        if block_end >= n - 1 {
            break;
        }
    }

    let mut out = Vec::with_capacity(n);
    let mut begin = n - 1;
    let mut end = n - 1;
    loop {
        let mut char_count: i64 = 0;
        while (max_chars == 0 || (max_chars > 0 && char_count < max_chars)) && begin > 0 {
            char_count += 1;
            begin -= 1;
            if is_newline(heb[begin]) {
                while begin > 0 && is_newline(heb[begin - 1]) {
                    begin -= 1;
                    char_count += 1;
                }
                break;
            }
        }
        if max_chars >= 0 && char_count == max_chars {
            let (mut new_count, mut new_begin) = (char_count, begin);
            while new_count > 0 {
                if is_blank(heb[new_begin]) || is_newline(heb[new_begin]) {
                    break;
                }
                new_begin += 1;
                new_count -= 1;
            }
            if new_count > 0 {
                begin = new_begin;
            }
        }
        let orig_begin = begin;
        if is_blank(heb[begin]) {
            heb[begin] = b'\n';
        }
        while begin <= end && is_newline(heb[begin]) {
            begin += 1;
        }
        if begin <= end {
            out.extend_from_slice(&heb[begin..=end]);
        }
        let mut i = orig_begin;
        while i <= end && is_newline(heb[i]) {
            out.push(heb[i]);
            i += 1;
        }
        begin = orig_begin;
        if begin == 0 {
            break;
        }
        begin -= 1;
        end = begin;
    }
    out
}

/// Zero-allocation slice version of [`basename`].
#[must_use]
pub fn basename_slice<'a>(path: &'a [u8], suffix: &[u8]) -> &'a [u8] {
    let mut end = path.len();
    while end > 0 && path[end - 1] == b'/' {
        end -= 1;
    }
    if end == 0 {
        return b"";
    }
    let mut start = end - 1;
    while start > 0 && path[start - 1] != b'/' {
        start -= 1;
    }
    if !suffix.is_empty() && suffix.len() < end - start && path[..end].ends_with(suffix) {
        end -= suffix.len();
    }
    &path[start..end]
}

/// `php_basename()` (POSIX, ASCII-compatible locale); backs
/// `basename(string $path, string $suffix = "")`.
pub fn basename(path: &[u8], suffix: &[u8]) -> Vec<u8> {
    basename_slice(path, suffix).to_vec()
}

/// `zend_dirname()` (POSIX): one level, borrowing from `path` or static `"/"`/`"."`.
#[inline]
pub fn dirname_once_slice(path: &[u8]) -> &[u8] {
    if path.is_empty() {
        return b"";
    }
    let mut end = path.len();
    while end > 0 && path[end - 1] == b'/' {
        end -= 1;
    }
    if end == 0 {
        return b"/";
    }
    while end > 0 && path[end - 1] != b'/' {
        end -= 1;
    }
    if end == 0 {
        return b".";
    }
    while end > 0 && path[end - 1] == b'/' {
        end -= 1;
    }
    if end == 0 {
        return b"/";
    }
    &path[..end]
}

/// Zero-copy `dirname(string $path, int $levels = 1)`, borrowing from `path`
/// or a static `"/"`/`"."` slice.
pub fn dirname_slice(path: &[u8], levels: i64) -> StdResult<&[u8]> {
    if levels == 1 {
        return Ok(dirname_once_slice(path));
    }
    if levels < 1 {
        return Err(StdError::arg_value(
            "dirname",
            2,
            "levels",
            "must be greater than or equal to 1",
        ));
    }
    let mut cur = path;
    let mut levels = levels;
    loop {
        let prev_len = cur.len();
        cur = dirname_once_slice(cur);
        levels -= 1;
        if !(cur.len() < prev_len && levels > 0) {
            break;
        }
    }
    Ok(cur)
}

/// Backs `dirname(string $path, int $levels = 1)`.
pub fn dirname(path: &[u8], levels: i64) -> StdResult<Vec<u8>> {
    dirname_slice(path, levels).map(<[u8]>::to_vec)
}

/// `PATHINFO_DIRNAME`.
pub const PATHINFO_DIRNAME: i64 = 1;
/// `PATHINFO_BASENAME`.
pub const PATHINFO_BASENAME: i64 = 2;
/// `PATHINFO_EXTENSION`.
pub const PATHINFO_EXTENSION: i64 = 4;
/// `PATHINFO_FILENAME`.
pub const PATHINFO_FILENAME: i64 = 8;
/// `PATHINFO_ALL`.
pub const PATHINFO_ALL: i64 = 15;

/// Result of `pathinfo()`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathInfo {
    /// A single component (string result).
    Part(Vec<u8>),
    /// `PATHINFO_ALL`: the array entries in PHP's order (`dirname` only
    /// when non-empty, `extension` only when the basename contains a dot).
    All(Vec<(&'static str, Vec<u8>)>),
}

/// Backs `pathinfo(string $path, int $flags = PATHINFO_ALL)`.
pub fn pathinfo(path: &[u8], opt: i64) -> StdResult<PathInfo> {
    if !(PATHINFO_DIRNAME..=PATHINFO_ALL).contains(&opt) {
        return Err(StdError::arg_value(
            "pathinfo",
            2,
            "flags",
            "must be one of the PATHINFO_* constants",
        ));
    }
    if opt < PATHINFO_ALL && (opt & (opt - 1)) != 0 {
        return Err(StdError::arg_value(
            "pathinfo",
            2,
            "flags",
            "must be only one of the PATHINFO_* constants",
        ));
    }
    // php_dirname() works on a C string copy: the result stops at a NUL.
    let dir = || {
        let d = dirname_once_slice(path);
        let cut = d.iter().position(|&c| c == 0).unwrap_or(d.len());
        d[..cut].to_vec()
    };
    if opt == PATHINFO_DIRNAME {
        return Ok(PathInfo::Part(dir()));
    }
    let base = basename(path, b"");
    if opt == PATHINFO_BASENAME {
        return Ok(PathInfo::Part(base));
    }
    let dot = base.iter().rposition(|&c| c == b'.');
    if opt == PATHINFO_EXTENSION {
        return Ok(PathInfo::Part(
            dot.map_or_else(Vec::new, |p| base[p + 1..].to_vec()),
        ));
    }
    let filename = dot.map_or_else(|| base.clone(), |p| base[..p].to_vec());
    if opt == PATHINFO_FILENAME {
        return Ok(PathInfo::Part(filename));
    }
    let mut all = Vec::new();
    let d = dir();
    if !d.is_empty() {
        all.push(("dirname", d));
    }
    if let Some(p) = dot {
        all.push(("basename", base.clone()));
        all.push(("extension", base[p + 1..].to_vec()));
    } else {
        all.push(("basename", base));
    }
    all.push(("filename", filename));
    Ok(PathInfo::All(all))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorKind;

    #[test]
    fn basics() {
        let mut n = Notices::new();
        assert_eq!(
            ucwords(b"hello world-foo", b" -", &mut n),
            b"Hello World-Foo"
        );
        assert_eq!(trim(b"  x \0", None, TrimMode::Both, &mut n), b"x");
        assert_eq!(trim(b"xxaxx", Some(b"x"), TrimMode::Left, &mut n), b"axx");
        assert_eq!(
            str_pad(b"5", 3, b"0", STR_PAD_LEFT).ok(),
            Some(b"005".to_vec())
        );
        assert_eq!(
            str_pad(b"ab", 7, b"xy", STR_PAD_BOTH).ok(),
            Some(b"xyabxyx".to_vec())
        );
        assert_eq!(
            wordwrap(b"The quick brown fox", 10, b"<br>", false).ok(),
            Some(b"The quick<br>brown fox".to_vec())
        );
        assert_eq!(
            wordwrap(b"A very long woooooooooooord.", 8, b"\n", true).ok(),
            Some(b"A very\nlong\nwooooooo\nooooord.".to_vec())
        );
        assert_eq!(
            nl2br(b"a\r\nb\n\rc\nd", false),
            b"a<br>\r\nb<br>\n\rc<br>\nd"
        );
        let hi = ZStr::from("Hi all");
        assert_eq!(strtr_chars(&hi, b"ai", b"eo").as_bytes(), b"Ho ell");
        let pairs = [(&b"Hi"[..], &b"Hello"[..]), (b"Hello", b"Hi"), (b"H", b"X")];
        assert_eq!(
            strtr_pairs(b"Hi all, I said Hello", &pairs, &mut n),
            b"Hello all, I said Hi"
        );
        assert_eq!(str_increment(b"Az").ok(), Some(b"Ba".to_vec()));
        assert_eq!(str_increment(b"zz").ok(), Some(b"aaa".to_vec()));
        assert_eq!(str_increment(b"99").ok(), Some(b"100".to_vec()));
        assert_eq!(str_decrement(b"Ba").ok(), Some(b"Az".to_vec()));
        assert_eq!(str_decrement(b"100").ok(), Some(b"99".to_vec()));
        assert_eq!(str_decrement(b"aaa").ok(), Some(b"zz".to_vec()));
        assert!(str_decrement(b"a").is_err());
        assert_eq!(basename(b"/etc/sudoers.d/", b".d"), b"sudoers");
        assert_eq!(dirname(b"/usr/local/lib", 2).ok(), Some(b"/usr".to_vec()));
        assert_eq!(dirname_once_slice(b"a"), b".");
        assert_eq!(dirname_once_slice(b"//a"), b"/");
        assert!(n.is_empty());
        assert_eq!(
            str_repeat(b"x", -1).map_err(|e| e.kind),
            Err(ErrorKind::ValueError)
        );
    }

    #[test]
    fn strtr_pair_conversion_is_lazy() {
        let pairs = [(&b""[..], 0), (b"a", 1), (b"aa", 2), (b"unused", 3)];
        let mut notices = Notices::new();
        let mut converted = Vec::new();
        let out = strtr_pairs_with(b"aaa", &pairs, &mut notices, |_, v, n, _| {
            if converted.is_empty() {
                assert_eq!(n.len(), 1);
                n.clear();
            }
            converted.push(*v);
            Ok::<_, ()>(v.to_string().into_bytes())
        });
        assert_eq!(out, Ok(b"21".to_vec()));
        assert_eq!(converted, [2, 1]);
        assert!(notices.is_empty());

        let out = strtr_pairs_with(b"", &pairs, &mut notices, |_, _, _, _| {
            Err::<Vec<u8>, _>("unexpected conversion")
        });
        assert_eq!(out, Ok(Vec::new()));
        assert!(notices.is_empty());
    }

    #[test]
    fn strtr_pair_conversion_errors_and_single_pair_order() {
        let mut notices = Notices::new();
        let pairs = [(&b""[..], 0)];
        let out = strtr_pairs_with(b"x", &pairs, &mut notices, |_, _, n, capacity| {
            assert!(n.is_empty());
            assert_eq!(capacity, 0);
            Ok::<_, ()>(b"ignored".to_vec())
        });
        assert_eq!(out, Ok(b"x".to_vec()));
        assert_eq!(notices.len(), 1);
        notices.clear();

        let out = strtr_pairs_with(b"x", &pairs, &mut notices, |_, _, _, _| {
            Err::<Vec<u8>, _>("conversion failed")
        });
        assert_eq!(out, Err("conversion failed"));
        assert!(notices.is_empty());

        let pairs = [(&b"a"[..], 0), (b"b", 1)];
        let mut converted = Vec::new();
        let out = strtr_pairs_with(b"ab", &pairs, &mut notices, |_, v, _, _| {
            converted.push(*v);
            Err::<Vec<u8>, _>("conversion failed")
        });
        assert_eq!(out, Err("conversion failed"));
        assert_eq!(converted, [0]);
    }

    #[test]
    fn in_place_and_sink_variants() {
        let mut n = Notices::new();
        assert_eq!(
            ucwords(b"hello wOrld-foo bar_baz", b" -", &mut n),
            b"Hello WOrld-Foo Bar_baz"
        );
        let mut buf = b"hello world".to_vec();
        ucwords_in_place(&mut buf, &UCWORDS_DEFAULT_MASK);
        assert_eq!(buf, b"Hello World");
        assert_eq!(str_pad(b"5", 3, b"ab", STR_PAD_BOTH).unwrap(), b"a5a");
        assert_eq!(str_pad(b"abc", 2, b"x", STR_PAD_LEFT).unwrap(), b"abc");
        assert_eq!(str_pad(b"1", 70, b"0", STR_PAD_LEFT).unwrap().len(), 70);
        assert_eq!(chunk_split(b"abcdefg", 3, b"|").unwrap(), b"abc|def|g|");
        assert_eq!(chunk_split(b"ab", 3, b"|").unwrap(), b"ab|");
        assert_eq!(
            nl2br(b"a\r\nb\n\rc\n", true),
            b"a<br />\r\nb<br />\n\rc<br />\n"
        );
        let mut text = b"The quick brown fox".to_vec();
        wordwrap_single_break(&mut text, b'\n', 10);
        assert_eq!(text, b"The quick\nbrown fox");
        // A negative width breaks at every space, as PHP does.
        let mut text = b"The quick brown fox sat".to_vec();
        wordwrap_single_break(&mut text, b'\n', -3);
        assert_eq!(text, b"The\nquick\nbrown\nfox\nsat");
        let mut text = b"The quick brown fox sat over the lazy dog".to_vec();
        wordwrap_single_break(&mut text, b'/', 15);
        assert_eq!(text, b"The quick brown/fox sat over/the lazy dog");
    }

    /// php-src's `wordwrap()` loop as it is, byte by byte: the reference
    /// the skipping loops are checked against.
    fn wordwrap_bytewise(text: &[u8], width: i64, brk: &[u8], cut: bool) -> Vec<u8> {
        let (len, blen) = (len_i64(text.len()), len_i64(brk.len()));
        let mut out = Vec::new();
        let copy = |out: &mut Vec<u8>, from: i64, to: i64| {
            out.extend_from_slice(&text[to_usize(from)..to_usize(to)]);
        };
        let (mut laststart, mut lastspace, mut current) = (0i64, 0i64, 0i64);
        if brk.len() == 1 && !cut {
            let mut buf = text.to_vec();
            while current < len {
                let c = text[to_usize(current)];
                if c == brk[0] {
                    laststart = current + 1;
                    lastspace = current + 1;
                } else if c == b' ' {
                    if current - laststart >= width {
                        buf[to_usize(current)] = brk[0];
                        laststart = current + 1;
                    }
                    lastspace = current;
                } else if current - laststart >= width && laststart != lastspace {
                    buf[to_usize(lastspace)] = brk[0];
                    laststart = lastspace + 1;
                }
                current += 1;
            }
            return buf;
        }
        while current < len {
            let c = text[to_usize(current)];
            if c == brk[0] && current + blen <= len && text[to_usize(current)..].starts_with(brk) {
                copy(&mut out, laststart, current + blen);
                current += blen - 1;
                laststart = current + 1;
                lastspace = current + 1;
            } else if c == b' ' {
                if current - laststart >= width {
                    copy(&mut out, laststart, current);
                    out.extend_from_slice(brk);
                    laststart = current + 1;
                }
                lastspace = current;
            } else if current - laststart >= width && cut && laststart >= lastspace {
                copy(&mut out, laststart, current);
                out.extend_from_slice(brk);
                laststart = current;
                lastspace = current;
            } else if current - laststart >= width && laststart < lastspace {
                copy(&mut out, laststart, lastspace);
                out.extend_from_slice(brk);
                lastspace += 1;
                laststart = lastspace;
            }
            current += 1;
        }
        if laststart != current {
            copy(&mut out, laststart, current);
        }
        out
    }

    #[test]
    fn wordwrap_skipping_matches_bytewise_loop() {
        // A small xorshift generator: texts of letters, spaces and break
        // bytes, every width from -1 to 12, one- and two-byte breaks.
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        // The second alphabet makes long words (the single break's jump).
        let alphabets: [&[u8]; 2] = [b"ab   x-\n|<>", b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaab -\n"];
        let breaks: [&[u8]; 5] = [b"\n", b"-", b" ", b"<>", b"\n\n"];
        for _ in 0..4000 {
            let alphabet = alphabets[usize::try_from(next() % 2).unwrap()];
            let n = usize::try_from(next() % 90).unwrap();
            let text: Vec<u8> = (0..n)
                .map(|_| alphabet[usize::try_from(next() % alphabet.len() as u64).unwrap()])
                .collect();
            for brk in breaks {
                for width in (-1..12).chain([17, 25, 40]) {
                    for cut in [false, true] {
                        if text.is_empty() || (width == 0 && cut) {
                            continue;
                        }
                        let want = wordwrap_bytewise(&text, width, brk, cut);
                        let got = wordwrap(&text, width, brk, cut).unwrap();
                        assert_eq!(
                            got,
                            want,
                            "wordwrap({:?}, {width}, {:?}, {cut})",
                            String::from_utf8_lossy(&text),
                            String::from_utf8_lossy(brk)
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn find2_finds_the_first_of_either_byte() {
        let hay = b"abcdefghijklmnopqrstuvwxyz ABCDEFG";
        for (i, &c) in hay.iter().enumerate() {
            assert_eq!(find2(hay, c, 0xff), hay.iter().position(|&x| x == c));
            assert_eq!(
                find2(&hay[i..], b' ', b'G'),
                hay[i..].iter().position(|&x| x == b' ' || x == b'G')
            );
        }
        assert_eq!(find2(b"", b'a', b'b'), None);
        assert_eq!(
            find2(
                &[0x80, 0x7f, 0x01, 0x00, 0xff, 0x80, 0x81, 0x20, 0x21],
                0x81,
                0x00
            ),
            Some(3)
        );
    }

    #[test]
    fn in_place_rot13_and_dirname_slice_match_allocating() {
        for s in [
            &b""[..],
            b"abcXYZ0123!@#",
            b"Hello, World! \xc3\xa9",
            b"NOPQRSTUVWXYZnopqrstuvwxyz",
        ] {
            let mut buf = s.to_vec();
            str_rot13_in_place(&mut buf);
            assert_eq!(buf, str_rot13(s));
        }
        for path in [
            &b""[..],
            b"/",
            b"///",
            b"foo",
            b"/foo",
            b"/foo/bar",
            b"/foo/bar/",
            b"/a/b/c/d/e",
            b"a/b/c",
        ] {
            for levels in [1, 2, 3, 10] {
                assert_eq!(
                    dirname_slice(path, levels).unwrap(),
                    dirname(path, levels).unwrap().as_slice()
                );
            }
            assert!(dirname_slice(path, 0).is_err());
        }
    }

    /// `strtr_chars()` of lengths around those a vector loop takes at once,
    /// against a translation byte by byte; the subject itself when no byte
    /// changes.
    #[test]
    fn strtr_chars_of_any_length() {
        for len in (0..70).chain([127, 128, 129, 1000]) {
            let src: Vec<u8> = (0..len)
                .map(|i| b"ab-c_d/\xc3\xa9"[(i * 7 + i / 5) % 9])
                .collect();
            for (from, to) in [
                (&b"-"[..], &b"_"[..]),
                (b"\xc3", b"x"),
                (b"-", b"-"),
                (b"-x", b"_"),
                (b"-_", b"+/"),
                (b"aab", b"xyz"),
                (b"-\xa9", b"-\xa8"),
                (b"zq", b"xy"),
                (b"", b"abc"),
            ] {
                let n = from.len().min(to.len());
                let want: Vec<u8> = src
                    .iter()
                    .map(|c| match from[..n].iter().rposition(|f| f == c) {
                        Some(at) => to[at],
                        None => *c,
                    })
                    .collect();
                let s = ZStr::from(&src[..]);
                let got = strtr_chars(&s, from, to);
                assert_eq!(got.as_bytes(), want, "{len} {from:?} {to:?}");
                let mut own = ZStr::from(&src[..]);
                strtr_in_place(&mut own, from, to);
                assert_eq!(own.as_bytes(), want, "{len} {from:?} {to:?}");
                let new = if n == 1 {
                    src.contains(&from[0])
                } else {
                    want != src
                };
                if len > 7 {
                    assert_eq!(ZStr::ptr_eq(&got, &s), !new, "{len} {from:?} {to:?}");
                }
            }
        }
    }

    /// `strtr` table helpers and `strtr_scan_into` match
    /// `strtr_chars()` and `strtr_scan_with()` across unchanged, changed,
    /// duplicate-key, and UTF-8 boundary cases.
    #[test]
    fn strtr_in_place_and_sink_parity() {
        for (src, from, to, expect_ascii) in [
            (&b""[..], &b"ab"[..], &b"cd"[..], true),
            (b"hello world", b"xyz", b"123", true),
            (b"hello world", b"lo", b"LO", true),
            (b"hello world", b"ll", b"XY", true),
            (b"hello world", b"he", b"he", true),
            (b"caf\xc3\xa9", b"ae", b"AE", true),
            (b"caf\xc3\xa9", b"\xc3\xa9", b"XY", false),
            (b"abc", b"a", b"\xff", false),
        ] {
            let want = strtr_chars(&ZStr::from(src), from, to).as_bytes().to_vec();
            let (xlat, ascii_ok) = strtr_build_table(from, to);
            assert_eq!(ascii_ok, expect_ascii, "ascii_ok({from:?}, {to:?})");
            match strtr_first_change(src, &xlat) {
                None => assert_eq!(want, src, "unchanged({src:?}, {from:?}, {to:?})"),
                Some(first) => {
                    let mut in_place = src.to_vec();
                    strtr_table_in_place_from(&mut in_place, first, &xlat);
                    assert_eq!(in_place, want);
                }
            }
        }

        // `strtr_scan_into` matches `strtr_scan_with`.
        let pairs: [(&[u8], &[u8]); 4] = [
            (b"Hi", b"Hello"),
            (b"Hello", b"Hi"),
            (b"H", b"X"),
            (b"world", b""),
        ];
        for src in [
            &b"Hi all, I said Hello world!"[..],
            b"nothing matches here",
            b"worldworld",
            b"HHiHello",
        ] {
            let mut keys = StrtrKeys::new();
            let mut map = std::collections::HashMap::new();
            for &(k, v) in &pairs {
                if keys.add(k, src.len()) {
                    map.insert(k, v);
                }
            }
            let want = strtr_scan_with(
                src,
                &keys,
                |k| map.get(k).copied(),
                |_, v, _| Ok::<_, ()>(v),
            )
            .unwrap();
            let mut sink = Vec::new();
            let changed = strtr_scan_into(
                src,
                &keys,
                &mut sink,
                |k| map.get(k).copied(),
                |_, v| Ok::<_, ()>(v),
            )
            .unwrap();
            assert_eq!(changed, want.is_some(), "changed({src:?})");
            if let Some(expected) = want {
                assert_eq!(sink, expected, "strtr_scan_into({src:?})");
            } else {
                assert!(sink.is_empty());
            }
        }
    }

    /// `wordwrap_into` and `wordwrap_single_break` match `wordwrap` across
    /// short-circuit (`len <= width`), negative/zero widths, single-byte,
    /// multi-byte, and `cut = true` cases.
    #[test]
    fn wordwrap_into_and_in_place_parity() {
        let texts: &[&[u8]] = &[
            b"",
            b"short",
            b"a b",
            b"a b ",
            b"The quick brown fox jumps over the lazy dog",
            b"supercalifragilisticexpialidocious word",
            b"line1\nline2\nline3   extra",
        ];
        let breaks: &[&[u8]] = &[b"\n", b" ", b"-", b"<br />", b"\r\n"];
        for &text in texts {
            for &brk in breaks {
                for width in [-2i64, 0, 1, 3, 5, 10, 75] {
                    for cut in [false, true] {
                        if !text.is_empty() && width == 0 && cut {
                            assert!(wordwrap_into(text, width, brk, cut, &mut Vec::new()).is_err());
                            continue;
                        }
                        let want = wordwrap(text, width, brk, cut).unwrap();
                        let mut sink = Vec::new();
                        wordwrap_into(text, width, brk, cut, &mut sink).unwrap();
                        assert_eq!(
                            sink, want,
                            "wordwrap_into({text:?}, {width}, {brk:?}, {cut})"
                        );
                        if brk.len() == 1 && !cut {
                            let mut buf = text.to_vec();
                            wordwrap_single_break(&mut buf, brk[0], width);
                            assert_eq!(
                                buf, want,
                                "wordwrap_single_break({text:?}, {width}, {brk:?})"
                            );
                        }
                    }
                }
            }
        }
    }

    /// `strip_tags_in_place` and `strip_tags_into_sink` must match
    /// `crate::strip_tags::strip_tags` byte-for-byte on normal, nested, NUL,
    /// comment, PHP, XML, DOCTYPE, quote, and allowed-tag edge cases.
    #[test]
    fn strip_tags_in_place_and_sink_match_reference() {
        let cases: &[&[u8]] = &[
            b"",
            b"plain text with no tags at all 0123456789abcdef",
            b"a\0b\0c",
            b"<b>bold</b> text",
            b"<p>Hi <a href='x'>l</a><br/></p>",
            b"a < b > c",
            b"x<!-- comment -->y",
            b"x<?php echo '>'; ?>y",
            b"<?xml version='1.0' encoding='utf-8'?><root>ok</root>",
            b"<!DOCTYPE html><html><body>hi</body></html>",
            b"<a<!<!--x-->y>",
            b"<b><a<!<!--x-->y></b>",
            b"\0\0<a x='<?xm'>a<?l>text</a>",
            b"<p><b></b></p>",
            b"<div attr=\"a > b\">keep</div>",
            b"<a <b>nested</b>>after",
        ];
        let allows: &[Option<&[u8]>] = &[
            None,
            Some(b""),
            Some(b"<b>"),
            Some(b"<a><br><b>"),
            Some(b"<P><A>\0<b>"),
        ];
        for &src in cases {
            for &allow in allows {
                let want = crate::strip_tags::strip_tags(src, allow);
                let mut buf = src.to_vec();
                let new_len = strip_tags_in_place(&mut buf, allow);
                buf.truncate(new_len);
                assert_eq!(buf, want, "in_place({src:?}, {allow:?})");

                let mut sink = Vec::new();
                strip_tags_into_sink(src, allow, &mut sink);
                assert_eq!(sink, want, "into_sink({src:?}, {allow:?})");
            }
        }
        // Large (>512B) mixed HTML document.
        let mut big = Vec::new();
        for i in 0..40 {
            big.extend_from_slice(b"<p class=\"x\">Hello ");
            big.extend_from_slice(i.to_string().as_bytes());
            big.extend_from_slice(b" <a href='u'>link</a><!-- c --> &amp; 1 < 2\0!</p>");
        }
        for &allow in allows {
            let want = crate::strip_tags::strip_tags(&big, allow);
            let mut buf = big.clone();
            let new_len = strip_tags_in_place(&mut buf, allow);
            buf.truncate(new_len);
            assert_eq!(buf, want);
            let mut sink = Vec::new();
            strip_tags_into_sink(&big, allow, &mut sink);
            assert_eq!(sink, want);
        }
    }
}
