// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Lossless raw-byte `TEXT` encoding and database encoding helpers.
//!
//! Turso's `Value::Text` holds valid UTF-8 (`str`), whereas SQLite allows
//! arbitrary byte sequences inside `TEXT` values (and `PRAGMA encoding =
//! 'UTF-16le' | 'UTF-16be'`). This module maps invalid UTF-8 bytes
//! `0x80..=0xFF` bijectively into Plane 15 Private Use Area code points
//! `U+F0080..=U+F00FF` (with `U+F0100` escaping any literal PUA character in
//! `U+F0080..=U+F0100`). Valid UTF-8 strings take a zero-allocation fast path.
//!
//! Every `U+F0080..=U+F00FF` code point is 1 Unicode scalar value, so Turso's
//! `length()`, `substr()`, `upper()`, `lower()`, `trim()`, `replace()`,
//! `quote()`, `printf()`, `typeof()`, `CHECK`, `STRICT`, and `ORDER BY`
//! preserve invalid bytes as 1-character `TEXT` values automatically.
//! In the cells of a database a text has its raw bytes, as SQLite stores it: the
//! engine converts what goes into a cell and what comes out of one
//! ([`turso_core::raw_text`], which [`crate::ffi`] switches on and which has the
//! same form), for texts of any length and on pages of any fill.

use std::borrow::Cow;

/// Base of the Plane 15 PUA range used for raw invalid bytes (`U+F0080..=U+F00FF`).
const RAW_BASE: u32 = 0x000F_0000;
const RAW_MIN: char = '\u{F0080}';
const RAW_MAX: char = '\u{F00FF}';
/// Escape prefix for literal input characters in `U+F0080..=U+F0100`.
const ESCAPE_CHAR: char = '\u{F0100}';

/// Database text encoding (`PRAGMA encoding`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum DbEncoding {
    #[default]
    Utf8,
    Utf16le,
    Utf16be,
}

impl DbEncoding {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Utf8 => "UTF-8",
            Self::Utf16le => "UTF-16le",
            Self::Utf16be => "UTF-16be",
        }
    }

    pub fn parse(v: &str) -> Option<Self> {
        match v.to_ascii_lowercase().as_str() {
            "utf8" | "utf-8" => Some(Self::Utf8),
            "utf16" | "utf-16" | "utf16le" | "utf-16le" => Some(Self::Utf16le),
            "utf16be" | "utf-16be" => Some(Self::Utf16be),
            _ => None,
        }
    }
}

/// Whether all of `bytes` are below 0x80, as nearly every text of a database is.
/// Most are short: the first and the last bytes are looked at in one step each,
/// which may have some between them twice.
#[inline]
pub(crate) fn is_ascii(bytes: &[u8]) -> bool {
    const HIGH: u128 = u128::from_ne_bytes([0x80; 16]);
    if let (Some(first), Some(last)) = (bytes.first_chunk(), bytes.last_chunk()) {
        let ends = u128::from_ne_bytes(*first) | u128::from_ne_bytes(*last);
        return ends & HIGH == 0 && (bytes.len() <= 32 || is_long_ascii(bytes));
    }
    if let (Some(first), Some(last)) = (bytes.first_chunk(), bytes.last_chunk()) {
        let all = u64::from_ne_bytes(*first) | u64::from_ne_bytes(*last);
        return all & u64::from_ne_bytes([0x80; 8]) == 0;
    }
    bytes.iter().fold(0, |any, b| any | b) < 0x80
}

/// [`is_ascii`] of what isn't at the end. No byte makes it stop, so that many are
/// looked at in one step.
fn is_long_ascii(bytes: &[u8]) -> bool {
    let (blocks, _) = bytes.as_chunks::<16>();
    let any = blocks.iter().fold([0; 16], |mut any, block| {
        any.iter_mut().zip(block).for_each(|(a, b)| *a |= b);
        any
    });
    any.iter().all(|&b| b < 0x80)
}

/// Whether UTF-8 bytes might contain `U+F0080..=U+F0100` (whose UTF-8 encoding
/// always starts with `0xF3, 0xB0`).
#[inline]
pub(crate) fn has_sentinel_bytes(bytes: &[u8]) -> bool {
    !is_ascii(bytes) && has_sentinel_lead(bytes)
}

/// [`has_sentinel_bytes`] of a text that isn't ASCII.
fn has_sentinel_lead(bytes: &[u8]) -> bool {
    // No character that anybody has given a meaning begins with 0xF3. (Again all
    // of them are looked at, many in one step.)
    let any = bytes.iter().fold(0, |any, &b| any | u8::from(b == 0xF3)) != 0;
    any && bytes.windows(2).any(|w| w == [0xF3, 0xB0])
}

#[inline]
fn is_sentinel(c: char) -> bool {
    (RAW_MIN..=ESCAPE_CHAR).contains(&c)
}

/// `sql` if the engine can take it as it is: it is UTF-8 and has none of the
/// characters that stand for bytes, which a literal has to have escaped.
pub(crate) fn plain(sql: &[u8]) -> Option<&str> {
    let text = std::str::from_utf8(sql).ok()?;
    (!has_sentinel_bytes(sql)).then_some(text)
}

/// Encodes arbitrary raw bytes into a valid UTF-8 string losslessly.
pub(crate) fn encode_bytes(bytes: &[u8]) -> Cow<'_, str> {
    if let Ok(s) = std::str::from_utf8(bytes) {
        if !has_sentinel_bytes(bytes) || !s.chars().any(is_sentinel) {
            return Cow::Borrowed(s);
        }
    }
    let mut out = String::with_capacity(bytes.len() + 8);
    let mut rest = bytes;
    while !rest.is_empty() {
        match std::str::from_utf8(rest) {
            Ok(valid) => {
                push_escaped_valid(&mut out, valid);
                break;
            }
            Err(err) => {
                let good_len = err.valid_up_to();
                if good_len > 0 {
                    // SAFETY: `valid_up_to()` guarantees `rest[..good_len]` is valid UTF-8.
                    let good = std::str::from_utf8(&rest[..good_len]).unwrap_or("");
                    push_escaped_valid(&mut out, good);
                }
                let bad_len = err.error_len().unwrap_or(rest.len() - good_len);
                for &b in &rest[good_len..good_len + bad_len] {
                    // Invalid UTF-8 bytes are always >= 0x80.
                    if let Some(ch) = char::from_u32(RAW_BASE + u32::from(b)) {
                        out.push(ch);
                    }
                }
                rest = &rest[good_len + bad_len..];
            }
        }
    }
    Cow::Owned(out)
}

fn push_escaped_valid(out: &mut String, valid: &str) {
    if !has_sentinel_bytes(valid.as_bytes()) {
        out.push_str(valid);
        return;
    }
    for c in valid.chars() {
        if is_sentinel(c) {
            out.push(ESCAPE_CHAR);
        }
        out.push(c);
    }
}

/// Decodes a PUA-escaped UTF-8 string back into its original raw bytes.
pub(crate) fn decode_str(s: &str) -> Cow<'_, [u8]> {
    if !has_sentinel_bytes(s.as_bytes()) {
        return Cow::Borrowed(s.as_bytes());
    }
    let mut out = Vec::with_capacity(s.len());
    let mut chars = s.chars();
    let mut buf = [0u8; 4];
    while let Some(c) = chars.next() {
        if c == ESCAPE_CHAR {
            if let Some(next) = chars.next() {
                out.extend_from_slice(next.encode_utf8(&mut buf).as_bytes());
            }
        } else if (RAW_MIN..=RAW_MAX).contains(&c) {
            out.push((c as u32 - RAW_BASE) as u8);
        } else {
            out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
        }
    }
    Cow::Owned(out)
}

/// Counts the characters of a PUA-escaped string as `length()` does in the raw
/// bytes: one from 0xC0 on begins a character that all continuation bytes after
/// it belong to, and a NUL ends the text (ref: `lengthFunc` in func.c).
pub(crate) fn char_len(s: &str) -> i64 {
    let raw = decode_str(s);
    let mut count = 0;
    let mut in_char = false;
    for &b in raw.iter().take_while(|&&b| b != 0) {
        if !(in_char && b & 0xC0 == 0x80) {
            count += 1;
            in_char = b >= 0xC0;
        }
    }
    count
}

/// The length of the character at the start of `raw`, as `SQLITE_SKIP_UTF8()`
/// steps over it: a byte from 0xC0 on takes all continuation bytes after it.
fn char_at(raw: &[u8]) -> usize {
    match raw {
        [] => 0,
        [first, rest @ ..] if *first >= 0xC0 => {
            1 + rest.iter().take_while(|&&b| b & 0xC0 == 0x80).count()
        }
        _ => 1,
    }
}

/// What is left of `raw` after its first `n` characters; a NUL ends a text.
fn skip_chars(mut raw: &[u8], mut n: i64) -> &[u8] {
    while n > 0 && raw.first().is_some_and(|&b| b != 0) {
        raw = &raw[char_at(raw)..];
        n -= 1;
    }
    raw
}

/// `substr()` of a text (ref: `substrFunc` in func.c).
pub(crate) fn substr(raw: &[u8], start: i64, length: Option<i64>) -> &[u8] {
    let (mut from, before) = (start, length.is_some_and(|n| n < 0));
    let mut length = length.map_or(i64::MAX, i64::saturating_abs);
    if from < 0 {
        let mut rest = raw;
        while rest.first().is_some_and(|&b| b != 0) {
            rest = &rest[char_at(rest)..];
            from = from.saturating_add(1);
        }
        if from < 0 {
            length = length.saturating_add(from).max(0);
            from = 0;
        }
    } else if from > 0 {
        from -= 1;
    } else if length > 0 {
        length -= 1;
    }
    if before {
        from -= length;
        if from < 0 {
            length += from;
            from = 0;
        }
    }
    let rest = skip_chars(raw, from);
    &rest[..rest.len() - skip_chars(rest, length).len()]
}

/// `instr()` of two texts (ref: `instrFunc` in func.c).
pub(crate) fn instr(text: &[u8], part: &[u8]) -> i64 {
    let (mut rest, mut n) = (text, 1);
    while !rest.starts_with(part) {
        if rest.len() < part.len() {
            return 0;
        }
        let next = rest.iter().skip(1).take_while(|&&b| b & 0xC0 == 0x80);
        rest = &rest[(1 + next.count()).min(rest.len())..];
        n += 1;
    }
    n
}

/// `trim()`, `ltrim()` and `rtrim()` with the characters to take away (ref:
/// `trimFunc` in func.c).
pub(crate) fn trim<'a>(mut text: &'a [u8], set: &[u8], left: bool, right: bool) -> &'a [u8] {
    let (mut chars, mut rest) = (Vec::new(), set);
    while !rest.is_empty() {
        let (c, after) = rest.split_at(char_at(rest));
        chars.push(c);
        rest = after;
    }
    while let Some(c) = chars
        .iter()
        .find(|c| left && !text.is_empty() && text.starts_with(c))
    {
        text = &text[c.len()..];
    }
    while let Some(c) = chars
        .iter()
        .find(|c| right && !text.is_empty() && text.ends_with(c))
    {
        text = &text[..text.len() - c.len()];
    }
    text
}

/// `replace()` (ref: `replaceFunc` in func.c). Nothing takes the place of a
/// `part` that is empty or begins with a NUL.
pub(crate) fn replace(text: &[u8], part: &[u8], by: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len());
    let mut rest = text;
    if part.first().is_some_and(|&b| b != 0) {
        while let Some(at) = rest.windows(part.len()).position(|w| w == part) {
            out.extend_from_slice(&rest[..at]);
            out.extend_from_slice(by);
            rest = &rest[at + part.len()..];
        }
    }
    out.extend_from_slice(rest);
    out
}

/// The characters of a text up to a NUL, as `sqlite3Utf8Read()` reads them.
pub(crate) fn code_points(raw: &[u8]) -> Vec<u32> {
    let mut all = Vec::with_capacity(raw.len());
    let mut rest = raw;
    while rest.first().is_some_and(|&b| b != 0) {
        let (c, after) = rest.split_at(char_at(rest));
        let first = u32::from(c[0]);
        all.push(if first < 0xC0 {
            first
        } else {
            // `sqlite3Utf8Trans1`: the bits of the first byte.
            let bits = match first {
                0xC0..=0xDF => first & 0x1F,
                0xE0..=0xEF => first & 0x0F,
                0xF0..=0xF7 => first & 0x07,
                0xF8..=0xFB => first & 0x03,
                0xFC..=0xFD => first & 0x01,
                _ => 0,
            };
            let add = |all: u32, &b: &u8| (all << 6).wrapping_add(u32::from(b & 0x3F));
            match c[1..].iter().fold(bits, add) {
                n if n < 0x80 || n & 0xFFFF_F800 == 0xD800 || n & 0xFFFF_FFFE == 0xFFFE => 0xFFFD,
                n => n,
            }
        });
        rest = after;
    }
    all
}

/// What a pattern of `LIKE` or `GLOB` is compared with.
#[derive(Clone, Copy)]
pub(crate) enum Pattern {
    Like { any_case: bool, escape: Option<u32> },
    Glob,
}

/// Why a text does not match: another part of it may, or none can.
#[derive(PartialEq)]
enum Match {
    Yes,
    No,
    NoWildcard,
}

/// Whether the characters of `text` match `pattern`.
pub(crate) fn matches(pattern: &[u32], text: &[u32], kind: Pattern) -> bool {
    compared(pattern, text, kind) == Match::Yes
}

/// Takes the next character of `chars`: 0 at the end.
fn next(chars: &mut &[u32]) -> u32 {
    let Some((&c, rest)) = chars.split_first() else {
        return 0;
    };
    *chars = rest;
    c
}

/// Whether `found` is in the set of `GLOB` that `pattern` begins with, after its
/// `[`; `pattern` goes on behind it. A set without an end has nothing.
fn is_in_set(pattern: &mut &[u32], found: u32) -> bool {
    let (mut before, mut seen) = (0, false);
    let mut of_set = next(pattern);
    let inverted = of_set == u32::from('^');
    if inverted {
        of_set = next(pattern);
    }
    if of_set == u32::from(']') {
        seen = found == of_set;
        of_set = next(pattern);
    }
    while of_set != 0 && of_set != u32::from(']') {
        let is_range = of_set == u32::from('-')
            && before > 0
            && pattern.first().is_some_and(|&c| c != u32::from(']'));
        if is_range {
            of_set = next(pattern);
            seen |= (before..=of_set).contains(&found);
            before = 0;
        } else {
            seen |= found == of_set;
            before = of_set;
        }
        of_set = next(pattern);
    }
    of_set != 0 && seen != inverted
}

/// Ref: `patternCompare` in func.c.
fn compared(mut pattern: &[u32], mut text: &[u32], kind: Pattern) -> Match {
    const fn lower(c: u32) -> u32 {
        if c >= 0x41 && c <= 0x5A {
            c + 32
        } else {
            c
        }
    }
    let (all, one, other, any_case) = match kind {
        Pattern::Like { any_case, escape } => ('%', '_', escape.unwrap_or(0), any_case),
        Pattern::Glob => ('*', '?', u32::from('['), false),
    };
    // As `likeFunc()`: a wildcard that is the character of `ESCAPE` is none.
    let wildcard = |c: char| match u32::from(c) {
        c if c == other => 0,
        c => c,
    };
    let (all, one) = (wildcard(all), wildcard(one));
    loop {
        let mut c = next(&mut pattern);
        let mut escaped = false;
        if c == 0 {
            return if text.is_empty() {
                Match::Yes
            } else {
                Match::No
            };
        }
        if c == all {
            loop {
                c = next(&mut pattern);
                if c == one && one != 0 {
                    if next(&mut text) == 0 {
                        return Match::NoWildcard;
                    }
                } else if c != all {
                    break;
                }
            }
            if c == 0 {
                return Match::Yes;
            }
            if c == other {
                if matches!(kind, Pattern::Glob) {
                    let from_set = [&[c][..], pattern].concat();
                    while !text.is_empty() {
                        match compared(&from_set, text, kind) {
                            Match::No => text = &text[1..],
                            found => return found,
                        }
                    }
                    return Match::NoWildcard;
                }
                c = next(&mut pattern);
                if c == 0 {
                    return Match::NoWildcard;
                }
            }
            while !text.is_empty() {
                let found = next(&mut text);
                if found == c || (any_case && c < 0x80 && lower(found) == lower(c)) {
                    match compared(pattern, text, kind) {
                        Match::No => {}
                        found => return found,
                    }
                }
            }
            return Match::NoWildcard;
        }
        if c == other {
            if matches!(kind, Pattern::Glob) {
                let found = next(&mut text);
                if found == 0 || !is_in_set(&mut pattern, found) {
                    return Match::No;
                }
                continue;
            }
            c = next(&mut pattern);
            if c == 0 {
                return Match::No;
            }
            escaped = true;
        }
        let found = next(&mut text);
        let same = c == found
            || (any_case && c < 0x80 && found < 0x80 && lower(c) == lower(found))
            || (c == one && !escaped && found != 0);
        if !same {
            return Match::No;
        }
    }
}

/// Uppercase hexadecimal string for raw bytes.
pub(crate) fn upper_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Computes SQLite `hex(text)` according to the database's `PRAGMA encoding`
/// and raw-byte PUA escapes.
pub(crate) fn hex_of_text(s: &str, enc: DbEncoding) -> String {
    match enc {
        DbEncoding::Utf8 => upper_hex(&decode_str(s)),
        DbEncoding::Utf16le => {
            let mut bytes = Vec::with_capacity(s.len() * 2);
            for u in s.encode_utf16() {
                bytes.extend_from_slice(&u.to_le_bytes());
            }
            upper_hex(&bytes)
        }
        DbEncoding::Utf16be => {
            let mut bytes = Vec::with_capacity(s.len() * 2);
            for u in s.encode_utf16() {
                bytes.extend_from_slice(&u.to_be_bytes());
            }
            upper_hex(&bytes)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_two_bytes_of_a_sentinel_are_found_wherever_they_are() {
        for len in [0, 1, 2, 15, 255, 256, 257, 600] {
            let plain = vec![b'a'; len];
            assert!(!has_sentinel_bytes(&plain));
            for at in 0..len {
                let mut text = plain.clone();
                text[at] = 0xF3;
                assert!(!has_sentinel_bytes(&text), "{len} {at}");
                if at + 1 < len {
                    text[at + 1] = 0xB0;
                    assert!(has_sentinel_bytes(&text), "{len} {at}");
                }
            }
        }
    }

    #[test]
    fn roundtrip_raw_bytes_and_pua() {
        let cases: &[&[u8]] = &[
            b"",
            b"hello world",
            "café 🚀".as_bytes(),
            b"caf\xe9",
            b"\x00\xff\x80\xfe\x61",
            b"\xff",
            &[0x80, 0x81, 0xC0, 0xC1, 0xF5, 0xFE, 0xFF],
            "\u{F0080}\u{F00FF}\u{F0100}plain".as_bytes(),
        ];
        for &raw in cases {
            let enc = encode_bytes(raw);
            let dec = decode_str(&enc);
            assert_eq!(dec.as_ref(), raw);
        }
        // Valid UTF-8 takes zero-copy path.
        assert!(matches!(encode_bytes("café".as_bytes()), Cow::Borrowed(_)));
        assert!(matches!(decode_str("café"), Cow::Borrowed(_)));
        // Character count matches SQLite for mixed invalid UTF-8.
        assert_eq!(char_len(&encode_bytes(b"caf\xe9")), 4);
    }

    #[test]
    fn the_engine_has_the_same_form() {
        let mut raw = Vec::new();
        for a in [
            &b""[..],
            b"a",
            b"\xe9",
            b"\xc3",
            "\u{e9}\u{F00E9}\u{F0100}".as_bytes(),
        ] {
            for b in 0..=255 {
                raw.extend_from_slice(a);
                raw.push(b);
                let text = encode_bytes(&raw);
                assert_eq!(turso_core::raw_text::encode(&raw), text);
                assert_eq!(turso_core::raw_text::decode(&text), decode_str(&text));
            }
        }
    }

    /// The numbers are those of `SQLite` 3.46.
    #[test]
    fn length_counts_the_characters_of_the_bytes() {
        for (raw, len) in [
            (&b"caf\xe9"[..], 4),
            (b"\xe9\x80\x80\x80a", 2),
            (b"\x80\x80a", 3),
            (b"\xc3\x28", 2),
            (b"\xff\xe9", 2),
            (b"a\xe9\0b", 2),
        ] {
            assert_eq!(char_len(&encode_bytes(raw)), len, "{raw:x?}");
        }
    }

    #[test]
    fn hex_with_encodings() {
        assert_eq!(
            hex_of_text(&encode_bytes(b"caf\xe9"), DbEncoding::Utf8),
            "636166E9"
        );
        assert_eq!(hex_of_text("é", DbEncoding::Utf8), "C3A9");
        assert_eq!(hex_of_text("é", DbEncoding::Utf16le), "E900");
        assert_eq!(hex_of_text("é", DbEncoding::Utf16be), "00E9");
    }
}
