// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Conversion of `php-pcre`'s [`MatchArray`] results into PHP arrays.

use php_pcre::{
    Key, MatchArray, MatchRef, MatchSpans, Value as PValue, PREG_OFFSET_CAPTURE,
    PREG_UNMATCHED_AS_NULL,
};
use php_runtime::{ArrayKey, HashTable, Value, ZArray, ZStr};

/// Converts a [`MatchArray`] into a PHP array, preserving key order.
///
/// `utf` says the strings come from a `/u` match of a subject PCRE2
/// validated (or the caller vouched for): they are flagged valid UTF-8
/// as they are made, so a later `/u` match of a capture skips the check.
pub(crate) fn to_zarray(m: MatchArray, utf: bool) -> ZArray {
    let mut out = HashTable::with_capacity(m.len());
    for (k, v) in m {
        let key = match k {
            Key::Index(i) => ArrayKey::Int(i),
            Key::Name(n) => ArrayKey::Str(n),
        };
        out.insert(key, to_value(v, utf));
    }
    ZArray::from(out)
}

/// `preg_split()`'s list built straight from the `(start, end)` ranges of
/// [`php_pcre::split_spans`] over `subject`: the same table
/// [`to_zarray`] makes from the intermediate [`MatchArray`], with each
/// string made once, from the subject bytes. `whole_tail`: the last range
/// is the whole subject as the tail ([`php_pcre::split_with_tail`]), which
/// becomes that string itself, as `php_pcre_split_impl` adds it
/// (`ZVAL_STR_COPY(&tmp, subject_str)`); `utf`: see [`to_zarray`].
pub(crate) fn split_spans_to_zarray(
    spans: &[(usize, usize)],
    subject: &ZStr,
    utf: bool,
    offset_capture: bool,
    whole_tail: bool,
) -> ZArray {
    let bytes = subject.as_bytes();
    if !offset_capture && !whole_tail {
        return ZArray::from_list_sized(
            spans.len(),
            spans.iter().map(|&(start, end)| {
                if start == php_pcre::UNSET_SPAN {
                    Value::Str(ZStr::empty())
                } else {
                    Value::Str(str_utf(bytes.get(start..end).unwrap_or_default(), utf))
                }
            }),
        );
    }
    let mut out = HashTable::with_capacity_packed(spans.len());
    for (i, &(start, end)) in spans.iter().enumerate() {
        let unset = start == php_pcre::UNSET_SPAN;
        let val = if whole_tail && i + 1 == spans.len() {
            Value::Str(subject.clone())
        } else if unset {
            Value::Str(ZStr::empty())
        } else {
            Value::Str(str_utf(bytes.get(start..end).unwrap_or_default(), utf))
        };
        let _ = out.push(if offset_capture {
            offset_pair(val, if unset { -1 } else { php_offset(start) })
        } else {
            val
        });
    }
    ZArray::from(out)
}

/// Converts a single [`php_pcre::Value`] (`utf`: see [`to_zarray`]).
pub(crate) fn to_value(v: PValue, utf: bool) -> Value {
    match v {
        PValue::Str(s) if s.len() <= 1 => Value::Str(str_fast(&s)),
        PValue::Str(s) => {
            let z = ZStr::from(s);
            if utf {
                z.mark_valid_utf8();
            }
            Value::Str(z)
        }
        PValue::Null => Value::Null,
        PValue::Int(i) => Value::Int(i),
        PValue::Array(a) => Value::Array(to_zarray(a, utf)),
    }
}

/// `zend_string_init_fast()`: empty and one-byte strings are the interned
/// `ZSTR_EMPTY` / `ZSTR_CHAR` instances.
#[inline(always)]
#[allow(clippy::inline_always)]
fn str_fast(s: &[u8]) -> ZStr {
    match s {
        [] => ZStr::empty(),
        [c] => ZStr::from_byte(*c),
        _ => ZStr::from(s),
    }
}

/// [`str_fast`], flagged valid UTF-8 when `utf` (see [`to_zarray`];
/// interned strings keep their own flag).
#[inline(always)]
#[allow(clippy::inline_always)]
fn str_utf(s: &[u8], utf: bool) -> ZStr {
    let z = str_fast(s);
    if utf {
        z.mark_valid_utf8();
    }
    z
}

/// A byte offset as a PHP int.
fn php_offset(o: usize) -> i64 {
    i64::try_from(o).unwrap_or(i64::MAX)
}

/// `add_offset_pair()`'s `[match, offset]` array.
fn offset_pair(first: Value, offset: i64) -> Value {
    Value::Array(HashTable::pair_packed(first, Value::Int(offset)))
}

/// Stores the value of group `i` in a `$matches` with named groups, which
/// is a hash from its first element: under the group's name (the pattern's
/// own string, `pce->subpats_table`), if it has one, then under its number
/// (`add_named()` or `zend_hash_next_index_insert()` in
/// `populate_subpat_array()`). A name is never an integer in digits (it
/// starts with a letter or `_`) and the numbers come in order, each once.
/// An unmatched group does not replace what its name has (`(?J)`: the
/// group that matched wins).
#[inline]
fn add_group(out: &mut HashTable, name: Option<&ZStr>, i: usize, val: Value, matched: bool) {
    if let Some(name) = name {
        if matched || out.get_str(name).is_none() {
            drop(out.insert_str_raw_ref(name, val.clone()));
        }
    }
    let _ = out.lean_add_int(php_offset(i), val);
}

/// [`unnamed_subpats_table`] specialised for `flags == 0 && !re.has_mark()`:
/// a packed list of `m.count()` strings with no flag or mark branches.
#[inline]
pub(crate) fn unnamed_subpats_table_plain(m: MatchRef<'_>, utf: bool) -> HashTable {
    let groups = m.count();
    let mut out = HashTable::with_capacity_packed(groups);
    for i in 0..groups {
        let val = Value::Str(match m.group(i) {
            Some(bytes) => str_utf(bytes, utf),
            None => ZStr::empty(),
        });
        let _ = out.push(val);
    }
    out
}

/// `populate_subpat_array()` for a pattern without named groups, built
/// straight from the recorded offsets of `m`.
///
/// This is the `$matches` of the common `preg_match()` call; it yields
/// exactly the table [`to_zarray`] builds from `php-pcre`'s intermediate
/// [`MatchArray`] (same entries, order, capacity and string interning)
/// without materialising that array first. `num_subpats` is the capture
/// count plus one; groups past `m.count()` only appear with
/// `PREG_UNMATCHED_AS_NULL`. `utf`: see [`to_zarray`].
///
/// The groups are appended to a list made with its storage in place
/// (`zend_hash_next_index_insert_new` into the packed `subpats` of
/// `populate_subpat_array`); a `MARK` entry turns it into a hash, as in
/// php-src.
pub(crate) fn unnamed_subpats(
    m: MatchRef<'_>,
    num_subpats: usize,
    flags: i64,
    utf: bool,
) -> ZArray {
    ZArray::from(unnamed_subpats_table(m, num_subpats, flags, utf))
}

/// [`unnamed_subpats`]'s table, for a caller that puts it into an array it
/// already owns.
pub(crate) fn unnamed_subpats_table(
    m: MatchRef<'_>,
    num_subpats: usize,
    flags: i64,
    utf: bool,
) -> HashTable {
    let offset_capture = flags & PREG_OFFSET_CAPTURE != 0;
    let unmatched_as_null = flags & PREG_UNMATCHED_AS_NULL != 0;
    let groups = if unmatched_as_null {
        m.count().max(num_subpats)
    } else {
        m.count()
    };
    let mark = m.mark();
    let mut out = HashTable::with_capacity_packed(groups + usize::from(mark.is_some()));
    for i in 0..groups {
        #[allow(clippy::single_match_else)] // the None arm is a multi-line computation
        let val = match m.group(i) {
            Some(bytes) => {
                let s = Value::Str(str_utf(bytes, utf));
                if offset_capture {
                    offset_pair(s, php_offset(m.span(i).map_or(0, |(start, _)| start)))
                } else {
                    s
                }
            }
            None => {
                let unset = if unmatched_as_null {
                    Value::Null
                } else {
                    Value::Str(ZStr::empty())
                };
                if offset_capture {
                    offset_pair(unset, -1)
                } else {
                    unset
                }
            }
        };
        // A fresh list always takes the next index (0, 1, ...).
        let _ = out.push(val);
    }
    if let Some(mark) = mark {
        out.insert(
            ArrayKey::Str(ZStr::from("MARK")),
            Value::Str(str_utf(mark, utf)),
        );
    }
    out
}

/// `populate_subpat_array()` (no flags) for a pattern with named groups,
/// built straight from the recorded offsets of `m`: the table
/// [`to_zarray`] builds from `php-pcre`'s intermediate [`MatchArray`]. A
/// named group has its name key just before its numeric key; an unmatched
/// one never replaces an entry of its name that exists (`add_named`: with
/// `(?J)` the group that matched wins). `names` is
/// [`php_pcre::Regex::group_names`]; `utf`: see [`to_zarray`].
pub(crate) fn named_subpats_table(m: MatchRef<'_>, names: &[Option<ZStr>], utf: bool) -> HashTable {
    let count = m.count();
    let mark = m.mark();
    let named = names.iter().take(count).filter(|n| n.is_some()).count();
    let mut out = HashTable::with_capacity_mixed(count + named + usize::from(mark.is_some()));
    for i in 0..count {
        let group = m.group(i);
        let val = Value::Str(match group {
            Some(bytes) => str_utf(bytes, utf),
            None => ZStr::empty(),
        });
        let name = names.get(i).and_then(Option::as_ref);
        add_group(&mut out, name, i, val, group.is_some());
    }
    if let Some(mark) = mark {
        out.insert(
            ArrayKey::Str(ZStr::from("MARK")),
            Value::Str(str_utf(mark, utf)),
        );
    }
    out
}

/// [`named_subpats_table`] with `$flags` (`PREG_OFFSET_CAPTURE`,
/// `PREG_UNMATCHED_AS_NULL`): `populate_subpat_array`'s named branch. Each
/// value as [`unnamed_subpats_table`] makes it, under the group's name
/// first (an unmatched group's only when the name is not there yet:
/// `add_named`); with `PREG_UNMATCHED_AS_NULL` the groups past the last
/// matched one too, as unmatched.
pub(crate) fn named_subpats_table_with(
    m: MatchRef<'_>,
    names: &[Option<ZStr>],
    num_subpats: usize,
    flags: i64,
    utf: bool,
) -> HashTable {
    let offset_capture = flags & PREG_OFFSET_CAPTURE != 0;
    let unmatched_as_null = flags & PREG_UNMATCHED_AS_NULL != 0;
    let groups = if unmatched_as_null {
        m.count().max(num_subpats)
    } else {
        m.count()
    };
    let mark = m.mark();
    let named_count = names.iter().take(groups).filter(|n| n.is_some()).count();
    let mut out =
        HashTable::with_capacity_mixed(groups + named_count + usize::from(mark.is_some()));
    for i in 0..groups {
        let matched = i < m.count() && m.span(i).is_some();
        let val = if matched {
            let s = Value::Str(str_utf(m.group(i).unwrap_or_default(), utf));
            if offset_capture {
                offset_pair(s, php_offset(m.span(i).map_or(0, |(start, _)| start)))
            } else {
                s
            }
        } else {
            let unset = if unmatched_as_null {
                Value::Null
            } else {
                Value::Str(ZStr::empty())
            };
            if offset_capture {
                offset_pair(unset, -1)
            } else {
                unset
            }
        };
        let name = names.get(i).and_then(Option::as_ref);
        add_group(&mut out, name, i, val, matched);
    }
    if let Some(mark) = mark {
        out.insert(
            ArrayKey::Str(ZStr::from("MARK")),
            Value::Str(str_utf(mark, utf)),
        );
    }
    out
}

/// The `$matches` of `preg_match_all()` (pattern order, with optional
/// `PREG_OFFSET_CAPTURE` / `PREG_UNMATCHED_AS_NULL`) for a pattern with named
/// groups whose matches carry no `(*MARK)`: the sets of
/// [`match_all_plain_table`], each also under its group's name just before its
/// numeric key.
pub(crate) fn match_all_named_table(
    spans: &MatchSpans<'_>,
    subject: &[u8],
    names: &[Option<ZStr>],
    num_subpats: usize,
    flags: i64,
    utf: bool,
) -> HashTable {
    let offset_capture = flags & PREG_OFFSET_CAPTURE != 0;
    let unmatched_as_null = flags & PREG_UNMATCHED_AS_NULL != 0;
    let n = spans.match_count();
    let mut sets: Vec<HashTable> = (0..num_subpats)
        .map(|_| HashTable::with_capacity_packed(n))
        .collect();
    for m in spans.matches() {
        for (i, set) in sets.iter_mut().enumerate() {
            let val = if let Some((start, end)) = m.span(i) {
                let s = Value::Str(str_utf(subject.get(start..end).unwrap_or_default(), utf));
                if offset_capture {
                    offset_pair(s, php_offset(start))
                } else {
                    s
                }
            } else {
                let unset = if unmatched_as_null {
                    Value::Null
                } else {
                    Value::Str(ZStr::empty())
                };
                if offset_capture {
                    offset_pair(unset, -1)
                } else {
                    unset
                }
            };
            let _ = set.push(val);
        }
    }
    let named_count = names
        .iter()
        .take(num_subpats)
        .filter(|n| n.is_some())
        .count();
    let mut out = HashTable::with_capacity(num_subpats + named_count);
    for (i, set) in sets.into_iter().enumerate() {
        let arr = Value::Array(ZArray::from(set));
        if let Some(Some(name)) = names.get(i) {
            drop(out.insert_str_raw_ref(name, arr.clone()));
        }
        let _ = out.push(arr);
    }
    out
}

/// The `$matches` of `preg_match_all()` for a pattern without named
/// groups whose matches carry no `(*MARK)`, built straight from the
/// recorded offsets of `spans`: the table [`to_zarray`] builds from
/// [`php_pcre::MatchSpans::into_outcome`]'s intermediate arrays, without
/// making them. `flags` and `utf`: see [`unnamed_subpats`].
pub(crate) fn match_all_plain(
    spans: &MatchSpans<'_>,
    subject: &[u8],
    num_subpats: usize,
    flags: i64,
    utf: bool,
) -> ZArray {
    ZArray::from(match_all_plain_table(
        spans,
        subject,
        num_subpats,
        flags,
        utf,
    ))
}

/// [`match_all_plain`]'s table in pattern order and without flags, from
/// the offsets [`php_pcre::match_all_flat`] recorded: one list after the
/// other.
pub(crate) fn match_all_flat_table(
    flat: &[usize],
    n: usize,
    subject: &[u8],
    num_subpats: usize,
    utf: bool,
) -> HashTable {
    let mut out = HashTable::with_capacity_packed(num_subpats);
    for i in 0..num_subpats {
        let list = ZArray::from_list_sized(
            n,
            flat.chunks_exact(2 * num_subpats).map(|m| {
                Value::Str(match php_pcre::flat_span(m, i) {
                    Some((start, end)) => str_utf(subject.get(start..end).unwrap_or_default(), utf),
                    None => ZStr::empty(),
                })
            }),
        );
        let _ = out.push(Value::Array(list));
    }
    out
}

/// [`match_all_flat_table`] in set order (`PREG_SET_ORDER`): one list for
/// each match, up to the last group that took part in it.
pub(crate) fn match_all_set_table(
    flat: &[usize],
    n: usize,
    subject: &[u8],
    num_subpats: usize,
    utf: bool,
) -> HashTable {
    let mut out = HashTable::with_capacity_packed(n);
    for m in flat.chunks_exact(2 * num_subpats) {
        let groups = (1..num_subpats)
            .rev()
            .find(|&i| php_pcre::flat_span(m, i).is_some())
            .map_or(1, |i| i + 1);
        let set = ZArray::from_list_sized(
            groups,
            (0..groups).map(|i| {
                Value::Str(match php_pcre::flat_span(m, i) {
                    Some((start, end)) => str_utf(subject.get(start..end).unwrap_or_default(), utf),
                    None => ZStr::empty(),
                })
            }),
        );
        let _ = out.push(Value::Array(set));
    }
    out
}

/// [`match_all_flat_table`] with `PREG_OFFSET_CAPTURE` and/or
/// `PREG_UNMATCHED_AS_NULL`.
pub(crate) fn match_all_flat_table_with(
    flat: &[usize],
    n: usize,
    subject: &[u8],
    num_subpats: usize,
    flags: i64,
    utf: bool,
) -> HashTable {
    let offset_capture = flags & PREG_OFFSET_CAPTURE != 0;
    let unmatched_as_null = flags & PREG_UNMATCHED_AS_NULL != 0;
    let mut out = HashTable::with_capacity_packed(num_subpats);
    for i in 0..num_subpats {
        let list = ZArray::from_list_sized(
            n,
            flat.chunks_exact(2 * num_subpats).map(|m| {
                if let Some((start, end)) = php_pcre::flat_span(m, i) {
                    let s = Value::Str(str_utf(subject.get(start..end).unwrap_or_default(), utf));
                    if offset_capture {
                        offset_pair(s, php_offset(start))
                    } else {
                        s
                    }
                } else {
                    let unset = if unmatched_as_null {
                        Value::Null
                    } else {
                        Value::Str(ZStr::empty())
                    };
                    if offset_capture {
                        offset_pair(unset, -1)
                    } else {
                        unset
                    }
                }
            }),
        );
        let _ = out.push(Value::Array(list));
    }
    out
}

/// [`match_all_set_table`] with `PREG_OFFSET_CAPTURE` and/or
/// `PREG_UNMATCHED_AS_NULL`.
pub(crate) fn match_all_set_table_with(
    flat: &[usize],
    n: usize,
    subject: &[u8],
    num_subpats: usize,
    flags: i64,
    utf: bool,
) -> HashTable {
    let offset_capture = flags & PREG_OFFSET_CAPTURE != 0;
    let unmatched_as_null = flags & PREG_UNMATCHED_AS_NULL != 0;
    let mut out = HashTable::with_capacity_packed(n);
    for m in flat.chunks_exact(2 * num_subpats) {
        let groups = if unmatched_as_null {
            num_subpats
        } else {
            (1..num_subpats)
                .rev()
                .find(|&i| php_pcre::flat_span(m, i).is_some())
                .map_or(1, |i| i + 1)
        };
        let set = ZArray::from_list_sized(
            groups,
            (0..groups).map(|i| {
                if let Some((start, end)) = php_pcre::flat_span(m, i) {
                    let s = Value::Str(str_utf(subject.get(start..end).unwrap_or_default(), utf));
                    if offset_capture {
                        offset_pair(s, php_offset(start))
                    } else {
                        s
                    }
                } else {
                    let unset = if unmatched_as_null {
                        Value::Null
                    } else {
                        Value::Str(ZStr::empty())
                    };
                    if offset_capture {
                        offset_pair(unset, -1)
                    } else {
                        unset
                    }
                }
            }),
        );
        let _ = out.push(Value::Array(set));
    }
    out
}

/// [`match_all_plain`]'s table, for a caller that puts it into an array it
/// already owns.
pub(crate) fn match_all_plain_table(
    spans: &MatchSpans<'_>,
    subject: &[u8],
    num_subpats: usize,
    flags: i64,
    utf: bool,
) -> HashTable {
    let n = spans.match_count();
    if spans.is_set_order() {
        let mut out = HashTable::with_capacity_packed(n);
        for m in spans.matches() {
            let _ = out.push(Value::Array(unnamed_subpats(m, num_subpats, flags, utf)));
        }
        return out;
    }
    let offset_capture = flags & PREG_OFFSET_CAPTURE != 0;
    let unmatched_as_null = flags & PREG_UNMATCHED_AS_NULL != 0;
    let mut sets: Vec<HashTable> = (0..num_subpats)
        .map(|_| HashTable::with_capacity_packed(n))
        .collect();
    for m in spans.matches() {
        for (i, set) in sets.iter_mut().enumerate() {
            let val = if let Some((start, end)) = m.span(i) {
                let s = Value::Str(str_utf(subject.get(start..end).unwrap_or_default(), utf));
                if offset_capture {
                    offset_pair(s, php_offset(start))
                } else {
                    s
                }
            } else {
                let unset = if unmatched_as_null {
                    Value::Null
                } else {
                    Value::Str(ZStr::empty())
                };
                if offset_capture {
                    offset_pair(unset, -1)
                } else {
                    unset
                }
            };
            let _ = set.push(val);
        }
    }
    let mut out = HashTable::with_capacity_packed(num_subpats);
    for set in sets {
        let _ = out.push(Value::Array(ZArray::from(set)));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[allow(unused_imports)]
    use php_runtime::{KeyOwned, KeyRef, Kind, KindMut, Owned};

    #[test]
    fn keeps_order_and_types() {
        let mut m = MatchArray::new();
        m.set(Key::name(b"name"), PValue::Str(b"x".to_vec()));
        m.push(PValue::Str(b"x".to_vec()));
        m.push(PValue::Null);
        let mut inner = MatchArray::new();
        inner.push(PValue::Str(b"y".to_vec()));
        inner.push(PValue::Int(3));
        m.push(PValue::Array(inner));
        let z = to_zarray(m, false);
        let keys: Vec<ArrayKey> = z.keys().cloned().collect();
        assert_eq!(
            keys,
            vec![
                ArrayKey::Str(ZStr::from("name")),
                ArrayKey::Int(0),
                ArrayKey::Int(1),
                ArrayKey::Int(2)
            ]
        );
        assert!(matches!(
            z.get_int(1).map(Value::kind),
            Some(Kind::Undef | Kind::Null)
        ));
        match z.get_int(2).map(Value::kind) {
            Some(Kind::Array(a)) => {
                assert!(matches!(a.get_int(1).map(Value::kind), Some(Kind::Int(3))));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    /// The direct builder must agree with the general `MatchArray` path for
    /// every flag combination, including unset middle and trailing groups
    /// and `(*MARK)`.
    #[test]
    fn unnamed_subpats_matches_general_path() {
        let re = php_pcre::Regex::compile(b"/(a)(x)?(b)(y)?(*MARK:M)/").unwrap();
        let cfg = php_pcre::MatchConfig::default();
        for flags in [
            0,
            PREG_OFFSET_CAPTURE,
            PREG_UNMATCHED_AS_NULL,
            PREG_OFFSET_CAPTURE | PREG_UNMATCHED_AS_NULL,
        ] {
            for subject in [&b"zzab"[..], &b"zzq"[..]] {
                let spans = php_pcre::match_one_spans(&re, &cfg, subject, true, flags, 0);
                let direct = spans.matches().next().map_or_else(
                    || ZArray::from(HashTable::new()),
                    |m| unnamed_subpats(m, re.capture_count() + 1, flags, false),
                );
                let general = to_zarray(spans.into_outcome().matches.unwrap(), false);
                assert_eq!(
                    format!("{direct:?}"),
                    format!("{general:?}"),
                    "flags {flags}"
                );
                assert_eq!(direct.table_size(), general.table_size());
            }
        }
    }

    #[test]
    fn flat_offsets_give_the_same_lists() {
        let cfg = php_pcre::MatchConfig::default();
        for pattern in [
            &b"/(a)(x)?(b)?(y)?/"[..],
            b"/x*/u",
            b"/(?=(a))/",
            b"/zz/",
            b"/$/m",
        ] {
            let re = php_pcre::Regex::compile(pattern).unwrap();
            for subject in [&b""[..], b"zaaxab y", b"\n\n", "\u{e9}xx\u{e9}".as_bytes()] {
                let mut flat = Vec::new();
                let (n, error) =
                    php_pcre::match_all_flat(&re, &cfg, subject, &mut flat).expect("no mark");
                let groups = re.capture_count() + 1;
                let spans = php_pcre::match_all_spans(&re, &cfg, subject, true, 0, 0);
                assert_eq!(spans.result(), Ok(n));
                assert_eq!(spans.last_error(), Some(error));
                let a = match_all_flat_table(&flat, n, subject, groups, re.is_utf());
                let b = match_all_plain_table(&spans, subject, groups, 0, re.is_utf());
                assert_eq!(format!("{a:?}"), format!("{b:?}"));
            }
        }
        let re = php_pcre::Regex::compile(b"/a(*MARK:M)/").unwrap();
        assert!(php_pcre::match_all_flat(&re, &cfg, b"a", &mut Vec::new()).is_none());
    }

    /// `match_all_plain` must agree with the general `MatchArray` path for
    /// both orders and every flag combination.
    #[test]
    fn match_all_plain_matches_general_path() {
        let re = php_pcre::Regex::compile(b"/(a)(x)?(b)?/").unwrap();
        let cfg = php_pcre::MatchConfig::default();
        let num = re.capture_count() + 1;
        for order in [0, php_pcre::PREG_SET_ORDER] {
            for extra in [
                0,
                PREG_OFFSET_CAPTURE,
                PREG_UNMATCHED_AS_NULL,
                PREG_OFFSET_CAPTURE | PREG_UNMATCHED_AS_NULL,
            ] {
                for subject in [&b"zab a axb"[..], &b"zzq"[..]] {
                    let flags = order | extra;
                    let spans = php_pcre::match_all_spans(&re, &cfg, subject, true, flags, 0);
                    assert!(spans.is_recorded() && !spans.has_marks());
                    let direct = match_all_plain(&spans, subject, num, flags, false);
                    let general = to_zarray(spans.into_outcome().matches.unwrap(), false);
                    assert_eq!(
                        format!("{direct:?}"),
                        format!("{general:?}"),
                        "flags {flags}"
                    );
                }
            }
        }
    }

    /// `split_spans_to_zarray` must agree with the `MatchArray` path of
    /// `split_with_tail`.
    #[test]
    fn split_spans_match_general_path() {
        let re = php_pcre::Regex::compile(b"/(,)|(;)/").unwrap();
        let cfg = php_pcre::MatchConfig::default();
        let subject = ZStr::from("a,b;;c,");
        for flags in 0..8 {
            let (parts, whole) =
                php_pcre::split_with_tail(&re, &cfg, subject.as_bytes(), -1, flags).unwrap();
            let mut spans = Vec::new();
            let whole2 =
                php_pcre::split_spans(&re, &cfg, subject.as_bytes(), -1, flags, &mut spans)
                    .unwrap();
            assert_eq!(whole, whole2);
            let oc = flags & php_pcre::PREG_SPLIT_OFFSET_CAPTURE != 0;
            let direct = split_spans_to_zarray(&spans, &subject, false, oc, whole2);
            let general = to_zarray(parts, false);
            assert_eq!(
                format!("{direct:?}"),
                format!("{general:?}"),
                "flags {flags}"
            );
        }
    }

    /// Captures of a `/u` match are flagged valid UTF-8 as they are made
    /// (the strings of other matches are not); interned one-byte and empty
    /// strings keep their own flag.
    #[test]
    fn utf_captures_are_flagged() {
        // (Captures and mark past 7 bytes: a shorter string is kept in its
        // handle and answers from its bytes.)
        let re = php_pcre::Regex::compile(b"/([^ ]+) ([^ ]+)(*MARK:mark_name)/u").unwrap();
        let cfg = php_pcre::MatchConfig::default();
        let spans =
            php_pcre::match_one_spans(&re, &cfg, "h\u{e9}llo-world w".as_bytes(), true, 0, 0);
        let m = spans.matches().next().unwrap();
        for utf in [false, true] {
            let z = unnamed_subpats(m, re.capture_count() + 1, 0, utf);
            let Some(Kind::Str(g1)) = z.get_int(1).map(Value::kind) else {
                panic!("group 1 missing");
            };
            assert_eq!(g1.as_bytes(), "h\u{e9}llo-world".as_bytes());
            assert_eq!(g1.is_valid_utf8(), utf);
            let Some(Kind::Str(mark)) = z.get_str(b"MARK").map(Value::kind) else {
                panic!("MARK missing");
            };
            assert_eq!(mark.is_valid_utf8(), utf);
            let Some(Kind::Str(g2)) = z.get_int(2).map(Value::kind) else {
                panic!("group 2 missing");
            };
            assert!(g2.is_interned(), "one byte");
        }
        let mut general = MatchArray::new();
        general.push(PValue::Str(b"abcdefghij".to_vec()));
        let z = to_zarray(general.clone(), true);
        assert!(matches!(z.get_int(0).map(Value::kind), Some(Kind::Str(s)) if s.is_valid_utf8()));
        let z = to_zarray(general, false);
        assert!(matches!(z.get_int(0).map(Value::kind), Some(Kind::Str(s)) if !s.is_valid_utf8()));
    }

    /// The `$matches` of a pattern without names is a list (packed), as
    /// php-src's `populate_subpat_array` makes it; `MARK` makes a hash.
    #[test]
    fn unnamed_subpats_is_a_list_without_mark() {
        let re = php_pcre::Regex::compile(b"/(a)(b)/").unwrap();
        let cfg = php_pcre::MatchConfig::default();
        let spans = php_pcre::match_one_spans(&re, &cfg, b"ab", true, 0, 0);
        let z = unnamed_subpats(spans.matches().next().unwrap(), 3, 0, false);
        assert!(z.is_packed());
        assert_eq!(z.len(), 3);
        let spans = php_pcre::match_one_spans(&re, &cfg, b"ab", true, PREG_OFFSET_CAPTURE, 0);
        let z = unnamed_subpats(
            spans.matches().next().unwrap(),
            3,
            PREG_OFFSET_CAPTURE,
            false,
        );
        let Some(Kind::Array(pair)) = z.get_int(2).map(Value::kind) else {
            panic!("pair missing");
        };
        assert!(pair.is_packed());
        assert!(matches!(
            pair.get_int(1).map(Value::kind),
            Some(Kind::Int(1))
        ));
    }

    #[test]
    fn short_strings_are_interned() {
        assert!(str_fast(b"").is_interned());
        assert!(str_fast(b"a").is_interned());
        assert!(!str_fast(b"ab").is_interned());
    }

    #[test]
    fn named_groups_come_under_their_name_then_their_number() {
        let re = php_pcre::Regex::compile(b"/(?<a>x)(y)?(?<c>z)?/").unwrap();
        let cfg = php_pcre::MatchConfig::default();
        let spans = php_pcre::match_one_spans(&re, &cfg, b"x", true, 0, 0);
        let m = spans.matches().next().unwrap();
        let z = ZArray::from(named_subpats_table(m, re.group_names(), false));
        let keys: Vec<ArrayKey> = z.keys().cloned().collect();
        assert_eq!(
            keys,
            vec![
                ArrayKey::Int(0),
                ArrayKey::Str(ZStr::from("a")),
                ArrayKey::Int(1)
            ]
        );
        assert!(!z.is_packed());

        let flags = PREG_OFFSET_CAPTURE | PREG_UNMATCHED_AS_NULL;
        let spans = php_pcre::match_one_spans(&re, &cfg, b"x", true, flags, 0);
        let m = spans.matches().next().unwrap();
        let z = ZArray::from(named_subpats_table_with(
            m,
            re.group_names(),
            4,
            flags,
            false,
        ));
        let keys: Vec<ArrayKey> = z.keys().cloned().collect();
        assert_eq!(
            keys,
            vec![
                ArrayKey::Int(0),
                ArrayKey::Str(ZStr::from("a")),
                ArrayKey::Int(1),
                ArrayKey::Int(2),
                ArrayKey::Str(ZStr::from("c")),
                ArrayKey::Int(3)
            ]
        );
        for i in 0..4 {
            let Some(Kind::Array(pair)) = z.get_int(i).map(Value::kind) else {
                panic!("pair {i} missing");
            };
            assert!(pair.is_packed());
            let offset = if i < 2 { 0 } else { -1 };
            assert!(matches!(pair.get_int(1).map(Value::kind), Some(Kind::Int(o)) if *o == offset));
        }
    }
}
