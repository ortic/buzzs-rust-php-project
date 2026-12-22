// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Direct leaf builtins: more string functions (HTML escaping, trimming,
//! padding, splitting, distances, version comparison).
//!
//! This is the last group: its class ids end at 254 (255 is not a leaf
//! class), so it holds at most `GROUP_SIZE - 1` entries.

use super::strings::{fits, trim_args, with_default_charset, zstr_size, ELEM_EMPTY};
use super::Entry;
use crate::vm::Vm;
use php_runtime::string::ZStrBuilder;
use php_runtime::Kind;
use php_runtime::{Value, ZArray, ZStr};
use php_stdstr::error::Notices;
use php_stdstr::sink::ByteSink;
use php_stdstr::transform::{self, TrimMode};
use php_stdstr::{analysis, html, search, versioning};
use std::sync::Once;

/// A result built in a `ZStr` directly (ref: the `Out` of `php-ext-stdstr`).
pub(super) struct Out(pub(super) ZStrBuilder);

impl ByteSink for Out {
    #[inline]
    fn init(&mut self, capacity: usize) {
        self.0 = ZStrBuilder::with_capacity(capacity);
    }

    #[inline]
    fn push_byte(&mut self, b: u8) {
        self.0.push(b);
    }

    #[inline]
    fn push_slice(&mut self, s: &[u8]) {
        self.0.push_bytes(s);
    }
}

/// Builds the entity lookup tables once per process, outside the request's
/// memory accounting (they are process memory in php-src).
fn warm_tables() {
    static WARM: Once = Once::new();
    WARM.call_once(|| php_memlimit::persistent(html::init_tables));
}

/// `htmlspecialchars(string $string, int $flags = ..., ?string $encoding =
/// null, bool $double_encode = true)` (ref: `ext/standard/html.c`).
fn htmlspecialchars(vm: &Vm, args: &[&Value]) -> Option<Value> {
    let (s, flags, double) = match php_runtime::Kinds::of(args).as_slice() {
        &[Kind::Str(s)] => (s, html::DEFAULT_FLAGS, true),
        &[Kind::Str(s), Kind::Int(f)] | &[Kind::Str(s), Kind::Int(f), Kind::Undef | Kind::Null] => {
            (s, *f, true)
        }
        &[Kind::Str(s), Kind::Int(f), Kind::Undef | Kind::Null, Kind::Bool(d)] => (s, *f, *d),
        _ => return None,
    };
    if s.is_empty() {
        return Some(Value::Str(ZStr::empty()));
    }
    warm_tables();
    let mut notices = Notices::new();
    let mut out = Out(ZStrBuilder::new());
    let r = with_default_charset(vm, |cs| {
        html::htmlspecialchars_into(s.as_bytes(), flags, cs, double, &mut notices, &mut out)
    });
    if !notices.is_empty() {
        return None;
    }
    Some(Value::Str(match r {
        // `escape_html_entities()`: nothing to encode gives the input
        // itself (`zend_string_copy`, php-src master).
        html::Escaped::Unchanged => s.clone(),
        html::Escaped::Written => out.0.finish(),
        html::Escaped::Empty => ZStr::empty(),
    }))
}

/// `htmlspecialchars_decode(string $string, int $flags = ...)` (ref:
/// `ext/standard/html.c`).
fn htmlspecialchars_decode(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let (s, flags) = match *php_runtime::Kinds::of(args).as_slice() {
        [Kind::Str(s)] => (s, html::DEFAULT_FLAGS),
        [Kind::Str(s), Kind::Int(f)] => (s, *f),
        _ => return None,
    };
    warm_tables();
    let mut out = Out(ZStrBuilder::new());
    Some(Value::Str(
        if html::htmlspecialchars_decode_into(s.as_bytes(), flags, &mut out) {
            out.0.finish()
        } else {
            s.clone()
        },
    ))
}

/// `implode()` / `join()` of a list of scalars and nulls (ref:
/// `ext/standard/string.c` `php_implode()`); a reference, array or object
/// piece, a NaN, a glue that is not a string and a result the memory limit
/// may not allow are left to the handler.
pub(crate) fn implode(vm: &Vm, args: &[&Value]) -> Option<Value> {
    let r = implode_join(vm, args)?;
    if let Some(Kind::Array(p)) = args.last().map(|v| v.kind()) {
        crate::gc::implode_released(p);
    }
    Some(r)
}

/// [`implode`]'s join.
fn implode_join(vm: &Vm, args: &[&Value]) -> Option<Value> {
    let (glue, pieces) = match *php_runtime::Kinds::of(args).as_slice() {
        [Kind::Str(g), Kind::Array(p)] => (g.as_bytes(), p),
        [Kind::Array(p)] => (&[][..], p),
        _ => return None,
    };
    let glue_valid = args.len() == 1 || matches!(args[0].kind(), Kind::Str(g) if g.is_valid_utf8());
    let count = pieces.len();
    if count == 0 {
        return Some(Value::Str(ZStr::empty()));
    }
    let mut known = 0usize;
    let mut valid = count == 1 || glue_valid;
    let mut all_str = true;
    let mut all_int = true;
    for v in pieces.values() {
        match v.kind() {
            Kind::Str(s) => {
                known = known.saturating_add(s.len());
                valid &= s.is_valid_utf8();
                all_int = false;
            }
            Kind::Int(n) => {
                known = known.saturating_add(php_runtime::string::long_str_len(*n));
                all_str = false;
            }
            Kind::Float(f) if !f.is_nan() => {
                known = known.saturating_add(24);
                all_str = false;
                all_int = false;
            }
            Kind::Undef | Kind::Null | Kind::Bool(_) => {
                known = known.saturating_add(1);
                all_str = false;
                all_int = false;
            }
            _ => return None,
        }
    }
    if count == 1 {
        if let Some(s) = pieces.values().next().and_then(Value::as_str) {
            return Some(Value::Str(s.clone()));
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
        return Some(Value::Str(ZStr::join_exact(glue, total, valid, strs)));
    }
    if all_int {
        // The exact size is known: each number written in place, a
        // one-byte glue (the usual `,`) stored, not copied.
        let out = ZStr::build(total, |out| {
            let mut at = 0;
            for (i, v) in pieces.values().enumerate() {
                if i > 0 {
                    if let [g] = glue {
                        out[at] = *g;
                    } else {
                        out[at..at + glue.len()].copy_from_slice(glue);
                    }
                    at += glue.len();
                }
                if let Kind::Int(n) = v.kind() {
                    let len = php_runtime::string::long_str_len(*n);
                    php_runtime::string::write_long_exact(*n, &mut out[at..at + len]);
                    at += len;
                }
            }
        });
        if valid {
            out.mark_valid_utf8();
        }
        return Some(Value::Str(out));
    }
    let mut out = ZStrBuilder::with_capacity(total);
    for (i, v) in pieces.values().enumerate() {
        if i > 0 {
            out.push_bytes(glue);
        }
        match v.kind() {
            Kind::Str(s) => out.push_bytes(s.as_bytes()),
            Kind::Int(n) => out.push_long(*n),
            Kind::Float(f) => {
                out.push_bytes(
                    php_runtime::float::format_double_zstr(*f, vm.precision, false).as_bytes(),
                );
            }
            Kind::Bool(true) => out.push_bytes(b"1"),
            _ => {}
        }
    }
    let out = out.finish();
    if valid && !out.is_valid_utf8() {
        out.mark_valid_utf8();
    }
    Some(Value::Str(out))
}

/// `ucfirst()`, `lcfirst()` (ref: `ext/standard/string.c`).
fn first_byte_mapped(args: &[&Value], map: fn(&u8) -> u8) -> Option<Value> {
    let &[Kind::Str(s)] = php_runtime::Kinds::of(args).as_slice() else {
        return None;
    };
    let Some(c) = s.as_bytes().first() else {
        return Some(Value::Str(ZStr::empty()));
    };
    let r = map(c);
    Some(Value::Str(if r == *c {
        s.clone()
    } else {
        ZStr::from_slice_mapped(s.as_bytes(), |b| b[0] = r)
    }))
}

fn ucfirst(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    first_byte_mapped(args, u8::to_ascii_uppercase)
}

fn lcfirst(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    first_byte_mapped(args, u8::to_ascii_lowercase)
}

fn trim(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    trim_args(args, TrimMode::Both)
}

fn ltrim(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    trim_args(args, TrimMode::Left)
}

fn rtrim(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    trim_args(args, TrimMode::Right)
}

/// `str_pad(string $string, int $length, string $pad_string = " ", int
/// $pad_type = STR_PAD_RIGHT)` (ref: `ext/standard/string.c`).
fn str_pad(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let (s, len, pad, ty) = match *php_runtime::Kinds::of(args).as_slice() {
        [Kind::Str(s), Kind::Int(l)] => (s, *l, &b" "[..], transform::STR_PAD_RIGHT),
        [Kind::Str(s), Kind::Int(l), Kind::Str(p)] => {
            (s, *l, p.as_bytes(), transform::STR_PAD_RIGHT)
        }
        [Kind::Str(s), Kind::Int(l), Kind::Str(p), Kind::Int(t)] => (s, *l, p.as_bytes(), *t),
        _ => return None,
    };
    let target = usize::try_from(len).unwrap_or(0);
    if target > s.len() && !pad.is_empty() && (0..=2).contains(&ty) {
        if !fits(zstr_size(target)) {
            return None;
        }
        // The result's size is known, and the call cannot fail: it is
        // written into its string, with no builder to grow and trim
        // (`php_str_pad`: the pad bytes cycled on each side).
        // The bytes before the input; the rest go after it.
        let num = target - s.len();
        let left = match ty {
            transform::STR_PAD_LEFT => num,
            transform::STR_PAD_BOTH => num / 2,
            _ => 0,
        };
        // A one-byte pad is a fill; a longer one is written once and then
        // doubled (`memcpy` of the part written so far), not cycled a byte
        // at a time.
        let fill = |dst: &mut [u8]| {
            if let [b] = pad {
                dst.fill(*b);
                return;
            }
            let n = dst.len();
            let first = pad.len().min(n);
            dst[..first].copy_from_slice(&pad[..first]);
            let mut done = first;
            while done < n {
                let k = (done / pad.len() * pad.len()).min(n - done);
                dst.copy_within(..k, done);
                done += k;
            }
        };
        return Some(Value::Str(ZStr::build(target, |dst| {
            let (head, rest) = dst.split_at_mut(left);
            fill(head);
            let (mid, tail) = rest.split_at_mut(s.len());
            mid.copy_from_slice(s.as_bytes());
            fill(tail);
        })));
    }
    let mut out = Out(ZStrBuilder::new());
    match transform::str_pad_into(s.as_bytes(), len, pad, ty, &mut out) {
        Ok(true) => Some(Value::Str(out.0.finish())),
        Ok(false) => Some(Value::Str(s.clone())),
        Err(_) => None,
    }
}

/// `str_split(string $string, int $length = 1)` (ref:
/// `ext/standard/string.c`).
fn str_split(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let (s, len) = match *php_runtime::Kinds::of(args).as_slice() {
        [Kind::Str(s)] => (s, 1),
        [Kind::Str(s), Kind::Int(l)] => (s, *l),
        _ => return None,
    };
    let chunk = usize::try_from(len).ok().filter(|&c| c > 0)?;
    let bytes = s.as_bytes();
    let pieces = bytes.len().div_ceil(chunk);
    if !fits(
        pieces
            .saturating_mul(ELEM_EMPTY)
            .saturating_add(bytes.len()),
    ) {
        return None;
    }
    Some(Value::Array(ZArray::from_list_sized(
        pieces,
        bytes.chunks(chunk).map(|p| Value::Str(ZStr::init_fast(p))),
    )))
}

/// `levenshtein(string $string1, string $string2, int $insertion_cost = 1,
/// int $replacement_cost = 1, int $deletion_cost = 1)` (ref:
/// `ext/standard/levenshtein.c`).
fn levenshtein(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let (a, b, ins, rep, del) = match *php_runtime::Kinds::of(args).as_slice() {
        [Kind::Str(a), Kind::Str(b)] => (a, b, 1, 1, 1),
        [Kind::Str(a), Kind::Str(b), Kind::Int(i), Kind::Int(r), Kind::Int(d)] => {
            (a, b, *i, *r, *d)
        }
        _ => return None,
    };
    // The first of the two workspace rows the handler reserves.
    if !a.is_empty() && !b.is_empty() && !fits(b.len().saturating_add(1).saturating_mul(8)) {
        return None;
    }
    Some(Value::Int(analysis::levenshtein(
        a.as_bytes(),
        b.as_bytes(),
        ins,
        rep,
        del,
    )))
}

/// `similar_text(string $string1, string $string2)` without `$percent` (a
/// by-reference parameter) (ref: `ext/standard/string.c`).
fn similar_text(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let &[Kind::Str(a), Kind::Str(b)] = php_runtime::Kinds::of(args).as_slice() else {
        return None;
    };
    Some(Value::Int(
        analysis::similar_text(a.as_bytes(), b.as_bytes()).0,
    ))
}

/// `version_compare(string $version1, string $version2, ?string $operator =
/// null)` of strings (ref: `ext/standard/versioning.c`).
fn version_compare(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let (a, b, op) = match php_runtime::Kinds::of(args).as_slice() {
        &[Kind::Str(a), Kind::Str(b)] | &[Kind::Str(a), Kind::Str(b), Kind::Undef | Kind::Null] => {
            (a, b, None)
        }
        &[Kind::Str(a), Kind::Str(b), Kind::Str(op)] => (a, b, Some(op)),
        _ => return None,
    };
    match op {
        None => Some(Value::Int(i64::from(versioning::version_compare(
            a.as_bytes(),
            b.as_bytes(),
        )))),
        Some(op) => versioning::version_compare_op(a.as_bytes(), b.as_bytes(), op.as_bytes())
            .ok()
            .map(Value::Bool),
    }
}

/// `str_replace()` of a string subject, without a count (ref:
/// `ext/standard/string.c` `php_str_replace_in_subject`): `$search` and
/// `$replace` strings, or arrays of strings (each search string applied
/// in turn to the result of the one before, paired with the replacement
/// at its position, or `""` past the end of an array). Anything else
/// (another type, which converts, or `$search` a string with an array
/// `$replace`, which throws) is the handler's.
pub(crate) fn str_replace(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    replace_values(args, false)
}

/// [`str_replace`], and `str_ireplace()` (`ci`).
pub(super) fn replace_values(args: &[&Value], ci: bool) -> Option<Value> {
    let &[search, replace, Kind::Str(subject)] = php_runtime::Kinds::of(args).as_slice() else {
        return None;
    };
    if subject.is_empty() {
        return Some(Value::Str(subject.clone()));
    }
    match (search, replace) {
        (Kind::Str(needle), Kind::Str(rep)) => {
            if needle.is_empty() {
                return Some(Value::Str(subject.clone()));
            }
            replace_one(subject, needle.as_bytes(), rep.as_bytes(), ci).map(Value::Str)
        }
        (Kind::Array(needles), Kind::Str(_) | Kind::Array(_)) => {
            let mut repl = match replace {
                Kind::Array(r) => Some(r.iter()),
                _ => None,
            };
            let mut cur = subject.clone();
            for (_, n) in needles {
                let Some(needle) = n.as_str() else {
                    return None;
                };
                let rep = match (&mut repl, replace) {
                    (Some(it), _) => match it.next().map(|(_, v)| v.kind()) {
                        Some(Kind::Str(r)) => r.as_bytes(),
                        Some(_) => return None,
                        None => &[][..],
                    },
                    (None, Kind::Str(r)) => r.as_bytes(),
                    _ => return None,
                };
                if needle.is_empty() {
                    continue;
                }
                cur = replace_one(&cur, needle.as_bytes(), rep, ci)?;
            }
            Some(Value::Str(cur))
        }
        _ => None,
    }
}

/// One search string `sb` (not empty) replaced by `rb` in `subject` (not
/// empty): the subject itself when the search string does not occur, else
/// one exactly sized result; `None` when the result would not fit the
/// memory limit.
fn replace_one(subject: &ZStr, sb: &[u8], rb: &[u8], ci: bool) -> Option<ZStr> {
    // The first matches' offsets are kept, so the copy does not search again.
    const KEPT: usize = 32;
    let find: fn(&[u8], &[u8]) -> Option<usize> = if ci {
        search::memnistr
    } else {
        search::memnstr
    };
    let hay = subject.as_bytes();
    let Some(first) = find(hay, sb) else {
        return Some(subject.clone());
    };
    if let (&[from], &[to], false) = (sb, rb, ci) {
        // One byte for another (`php_char_to_str_ex()`): the subject
        // copied, and the bytes from the first hit on swapped in one pass.
        return Some(ZStr::build(hay.len(), |dst| {
            dst.copy_from_slice(hay);
            for c in &mut dst[first + 1..] {
                if *c == from {
                    *c = to;
                }
            }
            dst[first] = to;
        }));
    }
    let mut at = [0usize; KEPT];
    at[0] = first;
    let mut count = 1usize;
    // How many of `at` hold offsets.
    let mut kept = KEPT;
    if let (&[b], false, true) = (sb, ci, hay.len() <= 512) {
        // One byte in a short subject: the hits after the first counted
        // eight bytes a step (the copy finds those past `KEPT` again).
        count += search::count_byte(&hay[first + 1..], b);
        kept = 1;
    } else {
        let mut p = first + sb.len();
        while let Some(r) = find(&hay[p..], sb) {
            if count < KEPT {
                at[count] = p + r;
            }
            count += 1;
            p += r + sb.len();
        }
    }
    let size = if rb.len() > sb.len() {
        let grown = hay
            .len()
            .saturating_add(count.saturating_mul(rb.len() - sb.len()));
        // The handler reserves the grown size first (the memory-limit check).
        if !fits(zstr_size(grown)) {
            return None;
        }
        grown
    } else {
        hay.len() - count * (sb.len() - rb.len())
    };
    if let (&[from], false, true) = (sb, ci, count * 16 >= hay.len()) {
        // One byte, hits closer than 16 bytes apart on average: the hits
        // found in one pass, eight bytes a step, rather than a search each.
        return Some(ZStr::build(size, |dst| {
            let (mut src, mut w) = (0, 0);
            search::for_each_byte(&hay[first..], from, |r| {
                let m = first + r;
                let n = m - src;
                dst[w..w + n].copy_from_slice(&hay[src..m]);
                w += n;
                dst[w..w + rb.len()].copy_from_slice(rb);
                w += rb.len();
                src = m + 1;
            });
            dst[w..].copy_from_slice(&hay[src..]);
        }));
    }
    Some(ZStr::build(size, |dst| {
        let (mut src, mut w) = (0, 0);
        for i in 0..count {
            let m = if i < kept {
                at[i]
            } else {
                src + find(&hay[src..], sb).unwrap_or(0)
            };
            let n = m - src;
            dst[w..w + n].copy_from_slice(&hay[src..m]);
            w += n;
            dst[w..w + rb.len()].copy_from_slice(rb);
            w += rb.len();
            src = m + sb.len();
        }
        dst[w..].copy_from_slice(&hay[src..]);
    }))
}

/// `sscanf($string, $format)` (without variables; a malformed format is the
/// handler's to report).
fn sscanf(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    use php_stdstr::scanf::{self, ScanValue, SscanfResult};
    let &[Kind::Str(s), Kind::Str(f)] = php_runtime::Kinds::of(args).as_slice() else {
        return None;
    };
    match scanf::sscanf_as(s.as_bytes(), f.as_bytes(), 0, |b: &[u8]| ZStr::new(b)).ok()? {
        SscanfResult::Array(None) => Some(Value::Null),
        SscanfResult::Array(Some(vals)) => Some(Value::Array(ZArray::from_values(
            vals.into_iter().map(|v| match v {
                None => Value::Null,
                Some(ScanValue::Int(i)) => Value::Int(i),
                Some(ScanValue::Float(x)) => Value::Float(x),
                Some(ScanValue::Str(b)) => Value::Str(b),
            }),
        ))),
        SscanfResult::Assigned { .. } => None,
    }
}

/// `preg_replace(string $pattern, string $replacement, string $subject,
/// int $limit = -1)` of a compiled pattern (ref: `ext/pcre/php_pcre.c`):
/// the PCRE extension's in-place hook answers it, or declines.
pub(crate) fn preg_replace(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let (p, r, s, limit) = match *php_runtime::Kinds::of(args).as_slice() {
        [Kind::Str(p), Kind::Str(r), Kind::Str(s)] => (p, r, s, -1),
        [Kind::Str(p), Kind::Str(r), Kind::Str(s), Kind::Int(l)] => (p, r, s, *l),
        _ => return None,
    };
    crate::ext::preg_replace_in_place(p, r, s, limit)
}

/// `preg_split(string $pattern, string $subject, int $limit = -1, int
/// $flags = 0)` of a compiled pattern (see [`preg_replace`]).
fn preg_split(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let (p, s, limit, flags) = match *php_runtime::Kinds::of(args).as_slice() {
        [Kind::Str(p), Kind::Str(s)] => (p, s, -1, 0),
        [Kind::Str(p), Kind::Str(s), Kind::Int(l)] => (p, s, *l, 0),
        [Kind::Str(p), Kind::Str(s), Kind::Int(l), Kind::Int(f)] => (p, s, *l, *f),
        _ => return None,
    };
    crate::ext::preg_split_in_place(p, s, limit, flags)
}

/// `preg_grep(string $pattern, array $array, int $flags = 0)` of a
/// compiled pattern and an array of strings (see [`preg_replace`]).
fn preg_grep(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let (p, a, flags) = match *php_runtime::Kinds::of(args).as_slice() {
        [Kind::Str(p), Kind::Array(a)] => (p, a, 0),
        [Kind::Str(p), Kind::Array(a), Kind::Int(f)] => (p, a, *f),
        _ => return None,
    };
    crate::ext::preg_grep_in_place(p, a, flags)
}

/// `json_encode($value, $flags = 0, $depth = 512)` of a plain value
/// (the JSON extension's hook declines any other shape).
fn json_encode(vm: &Vm, args: &[&Value]) -> Option<Value> {
    // `php_json_encode_array()` runs `php_json_check_stack_limit()` before
    // encoding any array, an empty one included (ext/json/json_encoder.c):
    // a leaf answer for an array is only correct while the native stack
    // provably is not exhausted, so an array takes the framed call — which
    // runs the check — unless the cached stack state says it is not.
    if matches!(args.first().map(|v| v.kind()), Some(Kind::Array(_)))
        && vm.native_stack_exhausted_cached() != Some(false)
    {
        return None;
    }
    crate::ext::json_encode_leaf(args, vm.serialize_precision)
}

/// `http_build_query($data, ...)` of plain data (the `standard`
/// extension's hook declines any other shape).
fn http_build_query(vm: &Vm, args: &[&Value]) -> Option<Value> {
    crate::ext::http_build_query_leaf(vm, args)
}

pub(super) const ENTRIES: &[Entry] = &[
    (b"preg_replace", preg_replace),
    (b"preg_split", preg_split),
    (b"htmlspecialchars", htmlspecialchars),
    (b"htmlspecialchars_decode", htmlspecialchars_decode),
    (b"ucfirst", ucfirst),
    (b"lcfirst", lcfirst),
    (b"trim", trim),
    (b"ltrim", ltrim),
    (b"rtrim", rtrim),
    (b"str_pad", str_pad),
    (b"str_split", str_split),
    (b"levenshtein", levenshtein),
    (b"similar_text", similar_text),
    (b"version_compare", version_compare),
    (b"str_replace", str_replace),
    (b"implode", implode),
    (b"join", implode),
    (b"mb_strwidth", super::mbstring::mb_strwidth),
    (b"mb_encoding_aliases", super::mbstring::mb_encoding_aliases),
    (b"mb_convert_kana", super::mbstring::mb_convert_kana),
    (b"sscanf", sscanf),
    (b"preg_grep", preg_grep),
    (b"json_encode", json_encode),
    (b"date_timezone_set", super::date::date_timezone_set),
    (b"date_time_set", super::date::date_time_set),
    (b"date_date_set", super::date::date_date_set),
    (b"date_isodate_set", super::date::date_isodate_set),
    (b"date_timestamp_set", super::date::date_timestamp_set),
    (b"http_build_query", http_build_query),
];

#[cfg(test)]
mod tests {
    use super::*;
    #[allow(unused_imports)]
    use php_runtime::{KeyOwned, KeyRef, Kind, KindMut, Owned};

    fn s(v: &str) -> Value {
        Value::Str(ZStr::from(v))
    }

    fn list(v: &[&str]) -> Value {
        Value::Array(ZArray::from_values(v.iter().map(|x| s(x))))
    }

    fn replaced(search: &Value, replace: &Value, subject: &str) -> Option<String> {
        let subject = s(subject);
        match replace_values(&[search, replace, &subject], false)?.into_owned() {
            Owned::Str(r) => Some(r.to_string_lossy()),
            _ => None,
        }
    }

    // Expected values from php8.5.
    #[test]
    fn array_replace_matches_php() {
        let two = list(&["o", "l"]);
        assert_eq!(
            replaced(&two, &list(&["0", "1"]), "hello world").as_deref(),
            Some("he110 w0r1d")
        );
        assert_eq!(
            replaced(&list(&["a", "b", "c"]), &list(&["b", "c"]), "aabbcc").as_deref(),
            Some("")
        );
        assert_eq!(
            replaced(&list(&["o", "", "l"]), &s("X"), "hello").as_deref(),
            Some("heXXX")
        );
        assert_eq!(
            replaced(&two, &list(&["0"]), "hello").as_deref(),
            Some("he0")
        );
        // A string search with an array replace throws: the handler's.
        assert!(replaced(&s("o"), &list(&["0"]), "hello").is_none());
        assert!(replaced(&list(&["o"]), &Value::Int(1), "hello").is_none());
    }
}
