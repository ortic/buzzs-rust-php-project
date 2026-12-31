// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! `ext/standard/string.c` functions.

use php_runtime::{KeyRef, Kind, Owned};
use std::borrow::Cow;
use std::cell::RefCell;

use php_runtime::string::ZStrBuilder;
use php_runtime::{HashTable, Value, ZArray, ZStr};
use php_stdstr::analysis::{self, CharCounts, WordCount};
use php_stdstr::error::Notices;
use php_stdstr::search::{self, Strtok};
use php_stdstr::sink::ByteSink;
use php_stdstr::transform::{self, TrimMode};
use php_stdstr::{compare, slashes, strip_tags};
use php_vm::ext::{Args, ModuleBuilder, VmResult};
use php_vm::Vm;

use crate::{assoc, bytes, check, emit, mem, opt_bytes, str_list, to_str, Out};

thread_local! {
    /// `BG(strtok_string)` / `BG(strtok_last)`.
    static STRTOK: RefCell<Strtok> = RefCell::new(Strtok::new());
}

/// `int|false` from an optional position.
fn pos_result(r: Option<i64>) -> Value {
    r.map_or(Value::Bool(false), Value::Int)
}

/// An optional `?int` argument.
fn opt_int(a: &Args, n: usize) -> Option<i64> {
    // `Z_PARAM_LONG_OR_NULL` read in place: `Args::opt` copied the value
    // out first only to test it for `null`.
    a.opt_int(n)
}

fn bin2hex(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    Ok(bytes(transform::bin2hex(a.zstr(0).as_bytes())))
}

fn hex2bin(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let mut n = Notices::new();
    let r = transform::hex2bin(a.zstr(0).as_bytes(), &mut n);
    emit(vm, n)?;
    Ok(opt_bytes(r))
}

fn strspn(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let r = search::strspn(
        a.zstr(0).as_bytes(),
        a.zstr(1).as_bytes(),
        a.int(2),
        opt_int(a, 3),
    );
    Ok(Value::Int(r))
}

fn strcspn(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let r = search::strcspn(
        a.zstr(0).as_bytes(),
        a.zstr(1).as_bytes(),
        a.int(2),
        opt_int(a, 3),
    );
    Ok(Value::Int(r))
}

fn strcoll(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    // The C library's result as it is, in the current `LC_COLLATE`.
    let r = php_stdarr::compare::strcoll(a.zstr(0).as_bytes(), a.zstr(1).as_bytes());
    Ok(Value::Int(i64::from(r)))
}

fn trim_impl(vm: &mut Vm, a: &Args, mode: TrimMode) -> VmResult<Value> {
    let s = a.zstr(0);
    if !a.has(1) {
        let r = transform::trim_default(s.as_bytes(), mode);
        let out = if r.len() == s.len() {
            s.into_owned()
        } else if r.is_empty() {
            ZStr::empty()
        } else {
            ZStr::from(r)
        };
        return Ok(Value::Str(out));
    }
    let what = a.zstr(1);
    let mut n = Notices::new();
    let r = transform::trim(s.as_bytes(), Some(what.as_bytes()), mode, &mut n);
    // `php_trim_int()`: the string itself when nothing was trimmed, the
    // shared empty string when everything was, else a copy.
    let out = if r.len() == s.len() {
        s.into_owned()
    } else if r.is_empty() {
        ZStr::empty()
    } else {
        ZStr::from(r)
    };
    if !n.is_empty() {
        emit(vm, n)?;
    }
    Ok(Value::Str(out))
}

fn trim(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    trim_impl(vm, a, TrimMode::Both)
}

fn ltrim(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    trim_impl(vm, a, TrimMode::Left)
}

fn rtrim(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    trim_impl(vm, a, TrimMode::Right)
}

fn wordwrap(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let width = if a.has(1) { a.int(1) } else { 75 };
    let brk_arg;
    let brk: &[u8] = if a.has(2) {
        brk_arg = a.zstr(2);
        brk_arg.as_bytes()
    } else {
        b"\n"
    };
    let text = a.zstr(0);
    let cut = a.bool(3);
    if !text.is_empty() && !brk.is_empty() && (width != 0 || !cut) {
        // The buffer php_wordwrap() allocates up front.
        let tl = text.len();
        let alloc = if brk.len() == 1 && !cut {
            tl
        } else if width > 0 {
            let chk = tl / usize::try_from(width).unwrap_or(usize::MAX) + 1;
            tl.saturating_add(chk.saturating_mul(brk.len()))
        } else {
            tl.saturating_mul(brk.len() + 1)
        };
        mem::check(vm, mem::zstr(alloc))?;
        if let ([b], false) = (brk, cut) {
            return Ok(Value::Str(ZStr::from_slice_mapped(
                text.as_bytes(),
                |buf| {
                    transform::wordwrap_single_break(buf, *b, width);
                },
            )));
        }
    }
    let r = transform::wordwrap(text.as_bytes(), width, brk, cut);
    Ok(bytes(check(vm, r)?))
}

fn explode(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let limit = if a.has(2) { a.int(2) } else { i64::MAX };
    let s = a.zstr(1);
    let sep = a.zstr(0);
    let pieces = mem::occurrences(s.as_bytes(), sep.as_bytes(), false) + 1;
    mem::check(
        vm,
        pieces.saturating_mul(mem::elem(0)).saturating_add(s.len()),
    )?;
    // `php_explode()` keeping every piece (a separator found, a limit
    // above the number of pieces): the list built to size, each piece
    // `zend_string_init_fast`, with no vector of the pieces first.
    if pieces > 1 && i64::try_from(pieces).is_ok_and(|p| limit >= p) {
        return Ok(Value::Array(ZArray::from_list_sized(
            pieces,
            search::split_all(sep.as_bytes(), s.as_bytes()).map(|p| Value::Str(ZStr::init_fast(p))),
        )));
    }
    let r = search::explode_slices(sep.as_bytes(), s.as_bytes(), limit);
    let parts = check(vm, r)?;
    // `php_explode()`: the input itself when it is not split
    // (`ZVAL_STR_COPY`), else `zend_string_init_fast` of each piece.
    Ok(Value::Array(ZArray::from_values(parts.into_iter().map(
        |p| {
            Value::Str(if p.len() == s.len() {
                ZStr::clone(&s)
            } else {
                ZStr::init_fast(p)
            })
        },
    ))))
}

/// `ZVAL_DEREF`: the value itself, or the one a reference points at
/// (a copy only then).
#[inline]
fn deref_cow(v: &Value) -> Cow<'_, Value> {
    match v.kind() {
        Kind::Reference(r) => Cow::Owned(r.get()),
        _ => Cow::Borrowed(v),
    }
}

/// Whether piece `v` keeps `php_implode`'s result `IS_STR_VALID_UTF8`
/// (see [`implode_valid_utf8`]).
#[inline]
fn piece_valid_utf8(v: &Value) -> bool {
    match v.kind() {
        Kind::Str(s) => s.is_valid_utf8(),
        Kind::Object(_) | Kind::Resource(_) => false,
        _ => true,
    }
}

/// `php_implode()`: the pieces joined straight into the result string
/// (one exactly sized allocation for string and integer pieces), with its
/// single-element case: the element's own string (`zval_get_string`, no
/// copy for a string). The result is flagged `IS_STR_VALID_UTF8` as
/// [`implode_valid_utf8`] says, worked out in the same pass.
///
/// The pieces are read where they lie (`ZEND_HASH_FOREACH_VAL` +
/// `ZVAL_DEREF`): a copy of each, made twice and dropped twice, plus a
/// third pass for the flag, cost about two thirds of a three-piece call.
fn implode_zstr(vm: &mut Vm, glue: &ZStr, pieces: &ZArray) -> VmResult<ZStr> {
    if pieces.is_empty() {
        return Ok(ZStr::empty());
    }
    if pieces.len() == 1 {
        if let Some((_, v)) = pieces.iter().next() {
            if let Kind::Str(s) = deref_cow(v).kind() {
                return Ok(s.clone());
            }
        }
    }
    if let Some(r) = implode_strings(vm, glue, pieces) {
        return r;
    }
    let mut known = 0usize;
    let mut valid = pieces.len() == 1 || glue.is_valid_utf8();
    for (_, v) in pieces {
        let v = deref_cow(v);
        known = known.saturating_add(match v.kind() {
            Kind::Str(s) => s.len(),
            Kind::Int(n) => php_runtime::string::long_str_len(*n),
            _ => 0,
        });
        valid &= piece_valid_utf8(&v);
    }
    let glue_bytes = glue.as_bytes();
    let total = known.saturating_add(
        glue_bytes
            .len()
            .saturating_mul(pieces.len().saturating_sub(1)),
    );
    mem::check(vm, mem::zstr(total))?;
    let mut out = ZStrBuilder::with_capacity(total);
    for (i, (_, v)) in pieces.iter().enumerate() {
        if i > 0 {
            out.push_bytes(glue.as_bytes());
        }
        let v = deref_cow(v);
        match v.kind() {
            Kind::Str(s) => out.push_bytes(s.as_bytes()),
            Kind::Int(n) => out.push_long(*n),
            _ => out.push_bytes(to_str(vm, &v)?.as_bytes()),
        }
    }
    let out = out.finish();
    if valid && !out.is_valid_utf8() {
        out.mark_valid_utf8();
    }
    Ok(out)
}

/// [`implode_zstr`] of two or more pieces that are all strings (not behind
/// references), the common case: `php_implode()`'s first pass sums the
/// lengths, then the result is allocated once and each piece and glue is
/// copied in (`ZStr::join_exact`), with no per-piece capacity or flag
/// work. `None`, having done nothing, when a piece is anything else.
fn implode_strings(vm: &mut Vm, glue: &ZStr, pieces: &ZArray) -> Option<VmResult<ZStr>> {
    let mut known = 0usize;
    let mut valid = glue.is_valid_utf8();
    for v in pieces.values() {
        let Kind::Str(s) = v.kind() else {
            return None;
        };
        known = known.saturating_add(s.len());
        valid &= s.is_valid_utf8();
    }
    let total = known.saturating_add(glue.len().saturating_mul(pieces.len().saturating_sub(1)));
    if let Err(e) = mem::check(vm, mem::zstr(total)) {
        return Some(Err(e));
    }
    let strs = pieces.values().map(|v| match v.kind() {
        Kind::Str(s) => s.as_bytes(),
        _ => &[],
    });
    Some(Ok(ZStr::join_exact(glue.as_bytes(), total, valid, strs)))
}

fn implode(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    // Both arguments are read in place (`Z_PARAM_ARRAY_HT_OR_STR`,
    // `Z_PARAM_ARRAY_HT_OR_NULL`): no copy of either per call.
    let first = a.at_ref(0);
    let second = a.opt_ref(1);
    let (glue, pieces) = match second.as_deref().map(|v| (v, v.kind())) {
        None => {
            if let Kind::Array(p) = first.kind() {
                (ZStr::empty(), p)
            } else {
                let fname = a.func_name();
                return Err(vm.throw(
                "TypeError",
                &format!(
                    "{fname}(): If argument #1 ($separator) is of type string, argument #2 ($array) must be of type array, null given"
                ),
            ));
            }
        }
        Some((_, Kind::Array(p))) => match first.kind() {
            Kind::Array(_) => {
                return Err(a.type_error(vm, 1, "must be of type string, array given"));
            }
            _ => (to_str(vm, &first)?, p),
        },
        Some((other, _)) => {
            let msg = format!("must be of type ?array, {} given", crate::type_name(other));
            return Err(a.type_error(vm, 2, &msg));
        }
    };
    // Also when a piece's conversion threw: php_implode() goes on to its
    // `GC_TRY_DTOR_NO_REF(pieces)`.
    let joined = implode_zstr(vm, &glue, pieces);
    php_vm::gc::implode_released(pieces);
    Ok(Value::Str(joined?))
}

/// Whether `php_implode` flags its result `IS_STR_VALID_UTF8`: an empty
/// array gives the (flagged) empty string, one element its own string,
/// more the glue's and every piece's copyable concat properties. Integers,
/// floats, bools, null and arrays (`"Array"`, a known string) convert to
/// ASCII; an object's or resource's string is not known here, so it
/// counts as unflagged.
#[cfg(test)]
fn implode_valid_utf8(glue: &ZStr, pieces: &ZArray) -> bool {
    let piece = |v: &Value| piece_valid_utf8(&v.deref());
    match pieces.len() {
        0 => true,
        1 => pieces.iter().all(|(_, v)| piece(v)),
        _ => glue.is_valid_utf8() && pieces.iter().all(|(_, v)| piece(v)),
    }
}

fn strtok(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let mut n = Notices::new();
    let r = if a.opt(1).is_some() {
        let (s, tok) = (a.str(0), a.str(1));
        STRTOK.with(|t| t.borrow_mut().start(s.as_bytes(), tok.as_bytes(), &mut n))
    } else {
        let tok = a.str(0);
        STRTOK.with(|t| t.borrow_mut().next(tok.as_bytes(), &mut n))
    };
    emit(vm, n)?;
    Ok(opt_bytes(r))
}

// `zend_string_toupper()` / `zend_string_tolower()`: the string itself
// when no byte changes, else one new string converted in place.
fn strtoupper(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    Ok(Value::Str(a.zstr(0).to_ascii_uppercase()))
}

fn strtolower(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    Ok(Value::Str(a.zstr(0).to_ascii_lowercase()))
}

fn str_increment(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let r = transform::str_increment(a.zstr(0).as_bytes());
    Ok(bytes(check(vm, r)?))
}

fn str_decrement(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let r = transform::str_decrement(a.zstr(0).as_bytes());
    Ok(bytes(check(vm, r)?))
}

fn slice_or_false(r: Option<&[u8]>) -> Value {
    r.map_or(Value::Bool(false), |s| Value::Str(ZStr::new(s)))
}

fn strstr(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    Ok(slice_or_false(search::strstr_slice(
        a.zstr(0).as_bytes(),
        a.zstr(1).as_bytes(),
        a.bool(2),
    )))
}

fn stristr(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    Ok(slice_or_false(search::stristr_slice(
        a.zstr(0).as_bytes(),
        a.zstr(1).as_bytes(),
        a.bool(2),
    )))
}

fn strrchr(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    Ok(slice_or_false(search::strrchr_slice(
        a.zstr(0).as_bytes(),
        a.zstr(1).as_bytes(),
        a.bool(2),
    )))
}

fn strpos(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let r = search::strpos(a.zstr(0).as_bytes(), a.zstr(1).as_bytes(), a.int(2));
    Ok(pos_result(check(vm, r)?))
}

fn stripos(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let r = search::stripos(a.zstr(0).as_bytes(), a.zstr(1).as_bytes(), a.int(2));
    Ok(pos_result(check(vm, r)?))
}

fn strrpos(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let r = search::strrpos(a.zstr(0).as_bytes(), a.zstr(1).as_bytes(), a.int(2));
    Ok(pos_result(check(vm, r)?))
}

fn strripos(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let r = search::strripos(a.zstr(0).as_bytes(), a.zstr(1).as_bytes(), a.int(2));
    Ok(pos_result(check(vm, r)?))
}

fn str_contains(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    Ok(Value::Bool(search::str_contains(
        a.zstr(0).as_bytes(),
        a.zstr(1).as_bytes(),
    )))
}

fn str_starts_with(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    Ok(Value::Bool(search::str_starts_with(
        a.zstr(0).as_bytes(),
        a.zstr(1).as_bytes(),
    )))
}

fn str_ends_with(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    Ok(Value::Bool(search::str_ends_with(
        a.zstr(0).as_bytes(),
        a.zstr(1).as_bytes(),
    )))
}

fn chunk_split(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let len = if a.has(1) { a.int(1) } else { 76 };
    let end_arg;
    let end: &[u8] = if a.has(2) {
        end_arg = a.zstr(2);
        end_arg.as_bytes()
    } else {
        b"\r\n"
    };
    let s = a.zstr(0);
    if len > 0 {
        let chunks = s.len() / usize::try_from(len).unwrap_or(usize::MAX) + 1;
        let alloc = s.len().saturating_add(chunks.saturating_mul(end.len()));
        mem::check(vm, mem::zstr(alloc))?;
    }
    let mut out = Out::new();
    let r = transform::chunk_split_into(s.as_bytes(), len, end, &mut out);
    check(vm, r)?;
    Ok(Value::Str(out.finish()))
}

fn substr(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let s = a.zstr(0);
    let r = search::substr(s.as_bytes(), a.int(1), a.opt_int(2));
    // `RETURN_STR_COPY(str)` for the whole string, else
    // `RETURN_STRINGL_FAST` (shared empty / one-character strings).
    Ok(Value::Str(if r.len() == s.len() {
        ZStr::clone(&s)
    } else {
        ZStr::init_fast(r)
    }))
}

/// Walks the values of an `array|int` argument of `substr_replace()` in
/// order (`HashPosition` over the defined slots).
struct Cursor {
    values: Vec<Value>,
    pos: usize,
}

impl Cursor {
    fn new(v: &Value) -> Option<Self> {
        match v.kind() {
            Kind::Array(arr) => Some(Self {
                values: arr.iter().map(|(_, v)| v.deref()).collect(),
                pos: 0,
            }),
            _ => None,
        }
    }

    fn next(&mut self) -> Option<Value> {
        let v = self.values.get(self.pos).cloned();
        if v.is_some() {
            self.pos += 1;
        }
        v
    }
}

fn substr_replace(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let subject = a.at(0);
    let repl = a.at(1);
    let from = a.at(2);
    let len = a.opt(3);
    let mut repl_cur = Cursor::new(&repl);
    let subjects = match subject.try_into_array() {
        Ok(subjects) => subjects,
        Err(subject) => {
            let s = to_str(vm, &subject)?;
            if matches!(from.kind(), Kind::Array(_)) {
                return Err(crate::throw(vm, &search::substr_replace_array_error(3)));
            }
            if len.as_ref().is_some_and(Value::is_array) {
                return Err(crate::throw(vm, &search::substr_replace_array_error(4)));
            }
            let r = match &mut repl_cur {
                Some(c) => match c.next() {
                    Some(v) => to_str(vm, &v)?,
                    None => ZStr::empty(),
                },
                None => to_str(vm, &repl)?,
            };
            let f = vm.value_to_int(&from)?;
            let l = match &len {
                Some(v) => Some(vm.value_to_int(v)?),
                None => None,
            };
            let sb = s.as_bytes();
            let (start, cut) = search::substr_replace_range(sb.len(), f, l);
            return Ok(Value::Str(ZStr::concat3(
                &sb[..start],
                r.as_bytes(),
                &sb[start + cut..],
            )));
        }
    };
    let repl_str = if repl_cur.is_none() {
        to_str(vm, &repl)?
    } else {
        ZStr::empty()
    };
    let mut from_cur = Cursor::new(&from);
    let from_long = if from_cur.is_none() {
        vm.value_to_int(&from)?
    } else {
        0
    };
    let mut len_cur = len.as_ref().and_then(Cursor::new);
    let len_long = match (&len, &len_cur) {
        (Some(v), None) => Some(vm.value_to_int(v)?),
        _ => None,
    };
    let mut estimate = 0usize;
    for (_, v) in &subjects {
        let len = match v.deref().into_owned() {
            Owned::Str(s) => s.len(),
            _ => 0,
        };
        let r = match repl.kind() {
            Kind::Array(_) => 0,
            _ => repl_str.len(),
        };
        estimate = estimate.saturating_add(mem::elem(len.saturating_add(r)));
    }
    mem::check(vm, estimate)?;
    let mut out = HashTable::new();
    for (k, v) in &subjects {
        let orig = to_str(vm, &v.deref())?;
        let f = match &mut from_cur {
            Some(c) => match c.next() {
                Some(x) => vm.value_to_int(&x)?,
                None => 0,
            },
            None => from_long,
        };
        let l = match &mut len_cur {
            Some(c) => match c.next() {
                Some(x) => Some(vm.value_to_int(&x)?),
                None => None,
            },
            None => len_long,
        };
        let r = match &mut repl_cur {
            Some(c) => match c.next() {
                Some(x) => to_str(vm, &x)?,
                None => ZStr::empty(),
            },
            None => repl_str.clone(),
        };
        let piece = search::substr_replace(orig.as_bytes(), r.as_bytes(), f, l);
        out.insert(k.clone(), bytes(piece));
    }
    Ok(Value::Array(ZArray::from_table(out)))
}

fn quotemeta(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    Ok(bytes(slashes::quotemeta(a.zstr(0).as_bytes())))
}

fn ord(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let mut n = Notices::new();
    let r = transform::ord(a.zstr(0).as_bytes(), &mut n);
    emit(vm, n)?;
    Ok(Value::Int(r))
}

fn chr(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let mut n = Notices::new();
    let c = transform::chr(a.int(0), &mut n);
    emit(vm, n)?;
    Ok(Value::Str(ZStr::from_byte(c)))
}

/// `php_ucfirst()` / `php_lcfirst()`: the interned empty string for an
/// empty argument (`RETURN_EMPTY_STRING()`), the argument itself when its
/// first byte does not change (`zend_string_copy`), else one copy with
/// the first byte changed (`zend_string_init`). A new string was made
/// every time (a copy into a vector and a second into the string).
fn first_byte_mapped(s: Cow<'_, ZStr>, map: fn(&u8) -> u8) -> ZStr {
    let Some(c) = s.as_bytes().first() else {
        return ZStr::empty();
    };
    let r = map(c);
    if r == *c {
        return s.into_owned();
    }
    ZStr::from_slice_mapped(s.as_bytes(), |b| b[0] = r)
}

fn ucfirst(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    Ok(Value::Str(first_byte_mapped(
        a.zstr(0),
        u8::to_ascii_uppercase,
    )))
}

fn lcfirst(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    Ok(Value::Str(first_byte_mapped(
        a.zstr(0),
        u8::to_ascii_lowercase,
    )))
}

fn ucwords(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let s = a.zstr(0);
    if s.is_empty() {
        return Ok(Value::Str(ZStr::empty()));
    }
    let mut n = Notices::new();
    let custom;
    let mask = if a.has(1) {
        custom = transform::ucwords_mask(a.zstr(1).as_bytes(), &mut n);
        &custom
    } else {
        &transform::UCWORDS_DEFAULT_MASK
    };
    let out = ZStr::from_slice_mapped(s.as_bytes(), |b| transform::ucwords_in_place(b, mask));
    emit(vm, n)?;
    Ok(Value::Str(out))
}

fn strtr(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let s = a.str(0);
    let from = a.at(1);
    if a.has(2) {
        // Z_PARAM_STR(from_str)
        let from = match from.kind() {
            Kind::Array(_) | Kind::Resource(_) => {
                let msg = format!("must be of type string, {} given", crate::type_name(&from));
                return Err(a.type_error(vm, 2, &msg));
            }
            Kind::Undef | Kind::Null => {
                vm.php_deprecated(
                    "Passing null to parameter #2 ($from) of type array|string is deprecated",
                )?;
                ZStr::empty()
            }
            _ => to_str(vm, &from)?,
        };
        // Z_PARAM_STRING(to, to_len), after `$from`.
        let to = a.at(2);
        match to.kind() {
            Kind::Str(_) => {}
            Kind::Undef | Kind::Null => {
                vm.php_deprecated(
                    "Passing null to parameter #3 ($to) of type ?string is deprecated",
                )?;
            }
            Kind::Array(_) | Kind::Resource(_) => {
                let msg = format!("must be of type string, {} given", crate::type_name(&to));
                return Err(a.type_error(vm, 3, &msg));
            }
            _ => vm.coerce_unchecked_arg(a, 2)?,
        }
        let to = a.str(2);
        if s.is_empty() {
            return Ok(bytes(ZStr::empty()));
        }
        return Ok(Value::Str(strtr_chars(s, from.as_bytes(), to.as_bytes())));
    }
    let pairs = match from.try_into_array() {
        Ok(pairs) => pairs,
        Err(from) => {
            let msg = format!("must be of type array, {} given", crate::type_name(&from));
            return Err(a.type_error(vm, 2, &msg));
        }
    };
    if s.is_empty() {
        return Ok(bytes(ZStr::empty()));
    }
    // `php_strtr_array()`: the subject itself for no pairs.
    if pairs.is_empty() {
        return Ok(Value::Str(s));
    }
    if pairs.len() == 1 {
        return strtr_one_pair(vm, s, &pairs);
    }
    Ok(Value::Str(strtr_table(vm, s, &pairs)?))
}

/// `php_strtr_ex()`: the subject itself (`zend_string_copy`) when no byte
/// changes (no `$from` byte, for one byte; no byte that translates to
/// another, for more), else the translated copy.
fn strtr_chars(s: ZStr, from: &[u8], to: &[u8]) -> ZStr {
    let n = from.len().min(to.len());
    let unchanged = match n {
        0 => true,
        1 => !s.as_bytes().contains(&from[0]),
        _ => false,
    };
    if unchanged {
        return s;
    }
    let r = transform::strtr(s.as_bytes(), from, to);
    if n > 1 && r == s.as_bytes() {
        return s;
    }
    ZStr::from(r)
}

/// `php_strtr_array()` of one pair: the replacement converted first, an
/// empty key warned about, and the subject itself when the key does not
/// occur (`php_char_to_str_ex()` / `php_str_to_str_ex()` return
/// `zend_string_copy(str)` then).
fn strtr_one_pair(vm: &mut Vm, s: ZStr, pairs: &ZArray) -> VmResult<Value> {
    let Some((k, v)) = pairs.iter().next() else {
        return Ok(Value::Str(s));
    };
    let key: Cow<'_, [u8]> = match k.kind() {
        KeyRef::Int(i) => Cow::Owned(i.to_string().into_bytes()),
        KeyRef::Str(k) => Cow::Borrowed(k.as_bytes()),
    };
    let val = to_str(vm, v)?;
    if key.is_empty() {
        vm.php_warning("Ignoring replacement of empty string")?;
        return Ok(Value::Str(s));
    }
    let count = mem::occurrences(s.as_bytes(), &key, false);
    if count == 0 {
        return Ok(Value::Str(s));
    }
    let hay = s.as_bytes();
    let grown = hay
        .len()
        .saturating_add(count.saturating_mul(val.len().saturating_sub(key.len())));
    mem::check(vm, mem::zstr(grown))?;
    let mut out = Vec::with_capacity(
        grown.saturating_sub(count.saturating_mul(key.len().saturating_sub(val.len()))),
    );
    let mut p = 0;
    while let Some(r) = search::memnstr(&hay[p..], &key) {
        out.extend_from_slice(&hay[p..p + r]);
        out.extend_from_slice(val.as_bytes());
        p += r + key.len();
    }
    out.extend_from_slice(&hay[p..]);
    Ok(bytes(out))
}

/// `php_strtr_array_ex()`: the keys summed up (an empty one warned about),
/// then the subject scanned with each candidate looked up in the pairs
/// array itself by its own hash (`zend_hash_str_find`; a numeric-looking
/// candidate finds an integer key, as php-src's table of the integer keys
/// as strings does), each replacement converted when it is used. The
/// subject itself when nothing is replaced (`RETURN_STR_COPY`). Copying
/// every key and value into a vector and a `SipHash` map first cost ~1,000
/// instructions a call.
fn strtr_table(vm: &mut Vm, s: ZStr, pairs: &ZArray) -> VmResult<ZStr> {
    let mut keys = transform::StrtrKeys::new();
    for (k, _) in pairs {
        let taken = match k.kind() {
            KeyRef::Int(i) => keys.add(i.to_string().as_bytes(), s.len()),
            KeyRef::Str(k) => keys.add(k.as_bytes(), s.len()),
        };
        if !taken && matches!(k.kind(), KeyRef::Str(k) if k.is_empty()) {
            vm.php_warning("Ignoring replacement of empty string")?;
        }
    }
    let mut alloc = s.len();
    let r = transform::strtr_scan_with(
        s.as_bytes(),
        &keys,
        |key| pairs.get_sym(key),
        |key, v, capacity| -> VmResult<ZStr> {
            let val = to_str(vm, v)?;
            alloc = alloc.saturating_sub(key.len()).saturating_add(val.len());
            if alloc > capacity {
                mem::check(vm, mem::zstr(alloc - capacity))?;
            }
            Ok(val)
        },
    )?;
    Ok(r.map_or(s, ZStr::from))
}

fn strrev(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let s = a.zstr(0);
    let src = s.as_bytes();
    Ok(Value::Str(ZStr::build(src.len(), |dst| {
        for (d, &c) in dst.iter_mut().zip(src.iter().rev()) {
            *d = c;
        }
    })))
}

fn similar_text(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let (sim, pct) = analysis::similar_text(a.zstr(0).as_bytes(), a.zstr(1).as_bytes());
    if a.has(2) {
        a.set_ref(2, Value::Float(pct));
    }
    Ok(Value::Int(sim))
}

/// A result of `len` bytes written by `fill`, or `s` itself when `len`
/// is `None` (nothing changed).
fn exact_or_same(s: &ZStr, len: Option<usize>, fill: impl FnOnce(&mut [u8])) -> Value {
    Value::Str(match len {
        None => s.clone(),
        Some(n) => ZStr::build(n, fill),
    })
}

/// As [`exact_or_same`], but nothing changed is a new string of the same
/// bytes, as `stripslashes()` (which copies its argument before working on
/// it) and `addcslashes()` (`php_addcslashes_str`) return.
fn exact_or_copy(s: &ZStr, len: Option<usize>, fill: impl FnOnce(&mut [u8])) -> Value {
    Value::Str(match len {
        None => ZStr::new(s.as_bytes()),
        Some(n) => ZStr::build(n, fill),
    })
}

fn addcslashes(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let s = a.zstr(0);
    if s.is_empty() {
        return Ok(Value::Str(ZStr::empty()));
    }
    let what = a.zstr(1);
    if what.is_empty() {
        // `RETURN_STR_COPY(str)`.
        return Ok(Value::Str(s.into_owned()));
    }
    let mut n = Notices::new();
    let mask = analysis::charmask(what.as_bytes(), "addcslashes", &mut n);
    emit(vm, n)?;
    let src = s.as_bytes();
    Ok(exact_or_copy(
        &s,
        slashes::addcslashes_len(src, &mask),
        |dst| slashes::addcslashes_to_slice(src, &mask, dst),
    ))
}

fn addslashes(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let s = a.zstr(0);
    let src = s.as_bytes();
    Ok(exact_or_same(&s, slashes::addslashes_len(src), |dst| {
        slashes::addslashes_to_slice(src, dst);
    }))
}

fn stripcslashes(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    Ok(bytes(slashes::stripcslashes(a.zstr(0).as_bytes())))
}

fn stripslashes(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let s = a.zstr(0);
    let src = s.as_bytes();
    Ok(exact_or_copy(&s, slashes::stripslashes_len(src), |dst| {
        slashes::stripslashes_to_slice(src, dst);
    }))
}

/// `php_str_replace_in_subject()`: applies `search`/`replace` to one
/// subject, converting array entries lazily exactly like PHP (so
/// conversion warnings repeat per subject and stop once the subject
/// becomes empty).
/// A string argument read in place when it is a string (no copy of the
/// handle), else converted ([`to_str`]).
fn str_cow<'a>(vm: &mut Vm, v: &'a Value) -> VmResult<Cow<'a, ZStr>> {
    match v.kind() {
        Kind::Str(s) => Ok(Cow::Borrowed(s)),
        _ => Ok(Cow::Owned(to_str(vm, v)?)),
    }
}

/// `php_str_to_str_ex()` / `php_str_to_str_i_ex()` for a non-empty
/// `search`: the subject itself when `search` does not occur (no
/// allocation), else one exactly sized result. `reserve` is called with the
/// grown size, before anything is built, when the result is larger than the
/// subject (the memory-limit check).
fn replace_found(
    subject: ZStr,
    search: &[u8],
    replace: &[u8],
    ci: bool,
    mut reserve: impl FnMut(usize) -> VmResult<()>,
) -> VmResult<(ZStr, i64)> {
    let find = |hay: &[u8]| {
        if ci {
            search::memnistr(hay, search)
        } else {
            search::memnstr(hay, search)
        }
    };
    let hay = subject.as_bytes();
    let Some(first) = find(hay) else {
        return Ok((subject, 0));
    };
    // The first matches' offsets are kept, so the copy does not search again.
    const KEPT: usize = 16;
    let mut at = [0usize; KEPT];
    at[0] = first;
    let mut count = 1usize;
    let mut p = first + search.len();
    while let Some(r) = find(&hay[p..]) {
        if count < KEPT {
            at[count] = p + r;
        }
        count += 1;
        p += r + search.len();
    }
    let size = if replace.len() > search.len() {
        let grown = hay
            .len()
            .saturating_add(count.saturating_mul(replace.len() - search.len()));
        reserve(grown)?;
        grown
    } else {
        hay.len() - count * (search.len() - replace.len())
    };
    let out = ZStr::build(size, |dst| {
        let (mut src, mut w) = (0, 0);
        for i in 0..count {
            let m = if i < KEPT {
                at[i]
            } else {
                src + find(&hay[src..]).unwrap_or(0)
            };
            let n = m - src;
            dst[w..w + n].copy_from_slice(&hay[src..m]);
            w += n;
            dst[w..w + replace.len()].copy_from_slice(replace);
            w += replace.len();
            src = m + search.len();
        }
        dst[w..].copy_from_slice(&hay[src..]);
    });
    Ok((out, i64::try_from(count).unwrap_or(i64::MAX)))
}

fn replace_in_subject(
    vm: &mut Vm,
    search: &Value,
    replace: &Value,
    subject: ZStr,
    ci: bool,
) -> VmResult<(ZStr, i64)> {
    if subject.is_empty() {
        return Ok((subject, 0));
    }
    let Kind::Array(searches) = search.kind() else {
        let s = str_cow(vm, search)?;
        let r = str_cow(vm, replace)?;
        if s.is_empty() {
            return Ok((subject, 0));
        }
        return replace_found(subject, &s, &r, ci, |n| mem::check(vm, mem::zstr(n)));
    };
    let mut repl_iter = if let Kind::Array(r) = replace.kind() {
        Some(r.iter())
    } else {
        None
    };
    let repl_one = if repl_iter.is_none() {
        to_str(vm, replace)?
    } else {
        ZStr::empty()
    };
    let mut subject = subject;
    let mut count = 0;
    for (_, entry) in searches {
        let s = to_str(vm, entry)?;
        let r = match &mut repl_iter {
            Some(it) => match it.next() {
                Some((_, v)) => to_str(vm, v)?,
                None => ZStr::empty(),
            },
            None => repl_one.clone(),
        };
        if s.is_empty() {
            continue;
        }
        let (out, n) = replace_found(subject, &s, &r, ci, |n| mem::check(vm, mem::zstr(n)))?;
        subject = out;
        if n > 0 {
            count += n;
            if subject.is_empty() {
                break;
            }
        }
    }
    Ok((subject, count))
}

fn str_replace_common(vm: &mut Vm, a: &Args, ci: bool) -> VmResult<Value> {
    // The arguments read in place (`Z_PARAM_ARRAY_HT_OR_STR` takes no
    // reference): copying the three out cost a clone and a drop each.
    let search = a.at_ref(0);
    let replace = a.at_ref(1);
    let subject = a.at_ref(2);
    if !matches!(search.kind(), Kind::Array(_)) && matches!(replace.kind(), Kind::Array(_)) {
        return Err(a.type_error(
            vm,
            2,
            "must be of type string when argument #1 ($search) is a string",
        ));
    }
    let mut count = 0;
    let result = if let Kind::Array(subjects) = subject.kind() {
        let mut out = HashTable::new();
        for (k, v) in subjects {
            let s = to_str(vm, &v.deref())?;
            let (r, n) = replace_in_subject(vm, &search, &replace, s, ci)?;
            count += n;
            out.insert(k.clone(), Value::Str(r));
        }
        Value::Array(ZArray::from_table(out))
    } else {
        let s = to_str(vm, &subject)?;
        let (r, n) = replace_in_subject(vm, &search, &replace, s, ci)?;
        count = n;
        Value::Str(r)
    };
    if a.has(3) {
        a.set_ref(3, Value::Int(count));
    }
    Ok(result)
}

fn str_replace(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    str_replace_common(vm, a, false)
}

fn str_ireplace(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    str_replace_common(vm, a, true)
}

fn hebrev(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    Ok(bytes(transform::hebrev(a.zstr(0).as_bytes(), a.int(1))))
}

fn nl2br(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let s = a.zstr(0);
    let bytes_in = s.as_bytes();
    let Some(first) = search::find_any_byte2(bytes_in, b'\n', b'\r') else {
        return Ok(Value::Str(s.into_owned()));
    };
    let xhtml = !a.has(1) || a.bool(1);
    let breaks = bytes_in[first..]
        .iter()
        .filter(|&&c| c == b'\n' || c == b'\r')
        .count();
    let tag = if xhtml { 6 } else { 4 };
    let total = bytes_in.len().saturating_add(breaks.saturating_mul(tag));
    mem::check(vm, mem::zstr(total))?;
    let mut out = Out::new();
    out.init(total);
    transform::nl2br_from(bytes_in, first, xhtml, &mut out);
    Ok(Value::Str(out.finish()))
}

fn strip_tags_fn(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let s = a.zstr(0);
    let s_bytes = s.as_bytes();
    // From its initial state only `<` and NUL change what is copied, into
    // a new string (`zend_string_init`) even then.
    if a.opt_ref(1).is_none() && search::find_any_byte2(s_bytes, b'<', 0).is_none() {
        return Ok(Value::Str(ZStr::new(s_bytes)));
    }
    let allowed = match a.opt(1).map(Value::into_owned) {
        None => None,
        Some(Owned::Array(list)) => {
            let mut tags = Vec::with_capacity(list.len());
            for (_, v) in &list {
                tags.push(to_str(vm, &v.deref())?.as_bytes().to_vec());
            }
            strip_tags::allowed_tags_from_list(&tags)
        }
        Some(v) => Some(to_str(vm, &Value::from(v))?.as_bytes().to_vec()),
    };
    if search::find_any_byte2(s_bytes, b'<', 0).is_none() {
        return Ok(Value::Str(ZStr::new(s_bytes)));
    }
    if s_bytes.len() <= 512 {
        let mut stack = [0u8; 512];
        let n = strip_tags::strip_tags_into(s_bytes, allowed.as_deref(), &mut stack);
        return Ok(Value::Str(ZStr::new(&stack[..n])));
    }
    let mut out = Out::new();
    transform::strip_tags_into_sink(s_bytes, allowed.as_deref(), &mut out);
    Ok(Value::Str(out.finish()))
}

/// `E_ERROR`.
const E_ERROR: i64 = 1;

/// Results up to this many bytes are built on the stack by `str_repeat()`.
const STR_REPEAT_STACK: usize = 256;

fn str_repeat(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let s = a.str(0);
    let times = a.int(1);
    if times >= 0 && (s.is_empty() || times == 0) {
        return Ok(Value::Str(ZStr::empty()));
    }
    // One repetition is the input itself (`RETURN_STR_COPY`, php-src
    // master; 8.5 builds a new string).
    if times == 1 {
        return Ok(Value::Str(s));
    }
    if times > 0 {
        let count = usize::try_from(times).unwrap_or(usize::MAX);
        let total = s.len().saturating_mul(count);
        if total > usize::MAX - 32 {
            // `safe_emalloc`.
            std::hint::cold_path();
            let msg = format!(
                "Possible integer overflow in memory allocation ({} * {times} + 32)",
                s.len()
            );
            return vm.error(E_ERROR, &msg).map(|()| Value::Null);
        }
        mem::check(vm, mem::zstr(total))?;
        // A short result is written straight into one exactly sized
        // string (`zend_string_safe_alloc` + the copies), with no
        // intermediate vector.
        if total <= STR_REPEAT_STACK {
            let mut buf = [0u8; STR_REPEAT_STACK];
            for chunk in buf[..total].chunks_exact_mut(s.len()) {
                chunk.copy_from_slice(s.as_bytes());
            }
            let out = ZStr::from(&buf[..total]);
            if s.is_valid_utf8() {
                out.mark_valid_utf8();
            }
            return Ok(Value::Str(out));
        }
        // A longer one too is one exactly sized string, as php-src's is
        // (`zend_string_safe_alloc(len, mult, 0, 0)`): a vector wrapped
        // into a string costs a second, small allocation, which
        // `memory_get_usage()` shows (ext/pcre/tests/bug81243.phpt compares
        // the usage around `str_repeat($s, 1)`).
        let out = ZStr::repeat(s.as_bytes(), count);
        // `ZSTR_COPY_CONCAT_PROPERTIES(result, input_str)`.
        if s.is_valid_utf8() {
            out.mark_valid_utf8();
        }
        return Ok(Value::Str(out));
    }
    // A negative count: the ValueError.
    let r = transform::str_repeat(s.as_bytes(), times);
    Ok(Value::Str(ZStr::from(check(vm, r)?)))
}

fn count_chars(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let r = analysis::count_chars(a.zstr(0).as_bytes(), a.int(1));
    Ok(match check(vm, r)? {
        CharCounts::Array(pairs) => assoc(
            pairs
                .into_iter()
                .map(|(b, c)| (i64::from(b), Value::Int(c))),
        ),
        CharCounts::Bytes(b) => bytes(b),
    })
}

fn strnatcmp(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    Ok(Value::Int(compare::strnatcmp(
        a.zstr(0).as_bytes(),
        a.zstr(1).as_bytes(),
        false,
    )))
}

fn strnatcasecmp(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    Ok(Value::Int(compare::strnatcmp(
        a.zstr(0).as_bytes(),
        a.zstr(1).as_bytes(),
        true,
    )))
}

fn strcmp(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    Ok(Value::Int(compare::strcmp(
        a.zstr(0).as_bytes(),
        a.zstr(1).as_bytes(),
    )))
}

fn strcasecmp(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    Ok(Value::Int(compare::strcasecmp(
        a.zstr(0).as_bytes(),
        a.zstr(1).as_bytes(),
    )))
}

fn strncmp(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let r = compare::strncmp(a.zstr(0).as_bytes(), a.zstr(1).as_bytes(), a.int(2));
    Ok(Value::Int(check(vm, r)?))
}

fn strncasecmp(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let r = compare::strncasecmp(a.zstr(0).as_bytes(), a.zstr(1).as_bytes(), a.int(2));
    Ok(Value::Int(check(vm, r)?))
}

fn substr_count(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let r = search::substr_count(
        a.zstr(0).as_bytes(),
        a.zstr(1).as_bytes(),
        a.int(2),
        opt_int(a, 3),
    );
    Ok(Value::Int(check(vm, r)?))
}

fn str_pad(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let pad_arg;
    let pad: &[u8] = if a.has(2) {
        pad_arg = a.zstr(2);
        pad_arg.as_bytes()
    } else {
        b" "
    };
    let ty = if a.has(3) {
        a.int(3)
    } else {
        transform::STR_PAD_RIGHT
    };
    let s = a.zstr(0);
    let len = a.int(1);
    let target = usize::try_from(len).unwrap_or(0);
    if target > s.len() && !pad.is_empty() && (0..=2).contains(&ty) {
        mem::check(vm, mem::zstr(target))?;
    }
    let mut out = Out::new();
    let r = transform::str_pad_into(s.as_bytes(), len, pad, ty, &mut out);
    Ok(Value::Str(if check(vm, r)? {
        out.finish()
    } else {
        ZStr::clone(&s)
    }))
}

fn str_rot13(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    Ok(bytes(transform::str_rot13(a.zstr(0).as_bytes())))
}

fn str_shuffle(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let mut s = a.zstr(0).as_bytes().to_vec();
    if s.len() <= 1 {
        return Ok(bytes(s));
    }
    // php_string_shuffle(): Fisher-Yates over the default (MT) engine,
    // which mt_rand() shares.
    let rand = Value::string("mt_rand");
    let mut left = s.len() - 1;
    while left > 0 {
        let max = i64::try_from(left).unwrap_or(i64::MAX);
        let r = vm.call_value(&rand, vec![Value::Int(0), Value::Int(max)])?;
        let idx = usize::try_from(vm.value_to_int(&r)?).unwrap_or(0).min(left);
        s.swap(left, idx);
        left -= 1;
    }
    Ok(bytes(s))
}

fn str_word_count(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let chars = a.opt(2).map(|_| a.str(2));
    let text = a.str(0);
    if a.int(1) != 0 {
        // Upper bound of the words: runs of word characters.
        let mut words = 0usize;
        let mut prev = false;
        for &c in text.as_bytes() {
            let w = c.is_ascii_alphabetic() || c == b'\'' || c == b'-' || chars.is_some();
            if w && !prev {
                words += 1;
            }
            prev = w;
        }
        mem::check(
            vm,
            words
                .saturating_mul(mem::elem(0))
                .saturating_add(text.len()),
        )?;
    }
    let mut n = Notices::new();
    let r = analysis::str_word_count(
        text.as_bytes(),
        a.int(1),
        chars.as_ref().map(ZStr::as_bytes),
        &mut n,
    );
    emit(vm, n)?;
    Ok(match check(vm, r)? {
        WordCount::Count(c) => Value::Int(c),
        WordCount::Words(w) => str_list(w),
        WordCount::Positions(p) => assoc(p.into_iter().map(|(pos, w)| (pos, bytes(w)))),
    })
}

fn str_split(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let len = if a.has(1) { a.int(1) } else { 1 };
    let s = a.str(0);
    if let Ok(chunk) = usize::try_from(len) {
        if chunk > 0 {
            let pieces = s.len().div_ceil(chunk);
            mem::check(
                vm,
                pieces.saturating_mul(mem::elem(0)).saturating_add(s.len()),
            )?;
        }
    }
    let r = transform::str_split(s.as_bytes(), len);
    let parts = check(vm, r)?;
    // Nothing to split: the shared empty array; one piece: the argument
    // itself (`GC_TRY_ADDREF(str)`).
    Ok(match parts.len() {
        0 => Value::Array(ZArray::new()),
        1 => Value::Array(ZArray::from_values([Value::Str(s)])),
        _ => str_list(parts),
    })
}

fn strpbrk(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let r = search::strpbrk(a.zstr(0).as_bytes(), a.zstr(1).as_bytes());
    Ok(opt_bytes(check(vm, r)?))
}

fn substr_compare(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let r = compare::substr_compare(
        a.zstr(0).as_bytes(),
        a.zstr(1).as_bytes(),
        a.int(2),
        opt_int(a, 3),
        a.bool(4),
    );
    Ok(Value::Int(check(vm, r)?))
}

const UTF8_DEPRECATION: &str = "visit the php.net documentation for various alternatives";

fn utf8_encode(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    Ok(bytes(transform::utf8_encode(a.zstr(0).as_bytes())))
}

fn utf8_decode(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    Ok(bytes(transform::utf8_decode(a.zstr(0).as_bytes())))
}

fn str_getcsv(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    use php_stdstr::csv;
    // `has()`, not the value: an omitted argument holds its stub default,
    // but zpp leaves C's `zend_string *` NULL then, which is what tells
    // csv_options() to deprecate an omitted `$escape`.
    let sep = a.has(1).then(|| a.zstr(1));
    let enc = a.has(2).then(|| a.zstr(2));
    let esc = a.has(3).then(|| a.zstr(3));
    let mut n = Notices::new();
    let opts = csv::csv_options(
        "str_getcsv",
        2,
        sep.as_deref().map(ZStr::as_bytes),
        enc.as_deref().map(ZStr::as_bytes),
        esc.as_deref().map(ZStr::as_bytes),
        &mut n,
    );
    emit(vm, n)?;
    let opts = check(vm, opts)?;
    let input = a.zstr(0);
    let input = input.as_bytes();
    let fields = search::count_byte(input, opts.delimiter) + 1;
    mem::check(
        vm,
        fields
            .saturating_mul(mem::elem(0))
            .saturating_add(input.len()),
    )?;
    // (Delimiters inside enclosures separate nothing.)
    let quoted = search::find_byte(input, opts.enclosure).is_some();
    let mut table = HashTable::with_capacity(if quoted { 0 } else { fields });
    let filled = csv::str_getcsv_with(input, &opts, |field| {
        let _ = table.push(Value::Str(ZStr::new(field)));
    });
    if !filled {
        let _ = table.push(Value::Null);
    }
    Ok(Value::Array(ZArray::from_table(table)))
}

/// `PHP_RSHUTDOWN_FUNCTION(basic)`: `strtok()`'s string goes.
fn reset_strtok(_vm: &mut Vm) {
    STRTOK.with(|t| *t.borrow_mut() = Strtok::new());
}

/// Registers the `string.c` functions.
pub(crate) fn register(m: &mut ModuleBuilder<'_>) {
    m.on_request_shutdown(reset_strtok);
    m.on_worker_request(|vm, _| reset_strtok(vm));
    m.function_static("bin2hex(string $string): string", bin2hex)
        .function_static("hex2bin(string $string): string|false", hex2bin)
        .function_static("strspn(string $string, string $characters, int $offset = 0, ?int $length = null): int", strspn)
        .function_static("strcspn(string $string, string $characters, int $offset = 0, ?int $length = null): int", strcspn)
        .function_static("strcoll(string $string1, string $string2): int", strcoll)
        .deprecated("8.6", "use Collator::compare() instead")
        .function_static("trim(string $string, string $characters = \" \\f\\n\\r\\t\\v\\0\"): string", trim)
        .function_static("rtrim(string $string, string $characters = \" \\f\\n\\r\\t\\v\\0\"): string", rtrim)
        .function_static("chop(string $string, string $characters = \" \\f\\n\\r\\t\\v\\0\"): string", rtrim)
        .function_static("ltrim(string $string, string $characters = \" \\f\\n\\r\\t\\v\\0\"): string", ltrim)
        .function_static("wordwrap(string $string, int $width = 75, string $break = \"\\n\", bool $cut_long_words = false): string", wordwrap)
        .function_static("explode(string $separator, string $string, int $limit = PHP_INT_MAX): array", explode)
        .function_static("implode(array|string $separator, ?array $array = null): string", implode)
        .function_static("join(array|string $separator, ?array $array = null): string", implode)
        .function_static("strtok(string $string, ?string $token = null): string|false", strtok)
        .function_static("strtoupper(string $string): string", strtoupper)
        .function_static("strtolower(string $string): string", strtolower)
        .function_static("str_increment(string $string): string", str_increment)
        .function_static("str_decrement(string $string): string", str_decrement)
        .function_static("stristr(string $haystack, string $needle, bool $before_needle = false): string|false", stristr)
        .function_static("strstr(string $haystack, string $needle, bool $before_needle = false): string|false", strstr)
        .function_static("strchr(string $haystack, string $needle, bool $before_needle = false): string|false", strstr)
        .function_static("strpos(string $haystack, string $needle, int $offset = 0): int|false", strpos)
        .function_static("stripos(string $haystack, string $needle, int $offset = 0): int|false", stripos)
        .function_static("strrpos(string $haystack, string $needle, int $offset = 0): int|false", strrpos)
        .function_static("strripos(string $haystack, string $needle, int $offset = 0): int|false", strripos)
        .function_static("strrchr(string $haystack, string $needle, bool $before_needle = false): string|false", strrchr)
        .function_static("str_contains(string $haystack, string $needle): bool", str_contains)
        .function_static("str_starts_with(string $haystack, string $needle): bool", str_starts_with)
        .function_static("str_ends_with(string $haystack, string $needle): bool", str_ends_with)
        .function_static("chunk_split(string $string, int $length = 76, string $separator = \"\\r\\n\"): string", chunk_split)
        .function_static("substr(string $string, int $offset, ?int $length = null): string", substr)
        .function_static("substr_replace(array|string $string, array|string $replace, array|int $offset, array|int|null $length = null): string|array", substr_replace)
        .function_static("quotemeta(string $string): string", quotemeta)
        .function_static("ord(string $character): int", ord)
        .function_static("chr(int $codepoint): string", chr)
        .function_static("ucfirst(string $string): string", ucfirst)
        .function_static("lcfirst(string $string): string", lcfirst)
        .function_static("ucwords(string $string, string $separators = \" \\t\\r\\n\\f\\v\"): string", ucwords)
        .function_static("strtr(string $string, @unchecked string|array $from, @unchecked ?string $to = null): string", strtr)
        .function_static("strrev(string $string): string", strrev)
        .function_static("similar_text(string $string1, string $string2, &$percent = null): int", similar_text)
        .function_static("addcslashes(string $string, string $characters): string", addcslashes)
        .function_static("addslashes(string $string): string", addslashes)
        .function_static("stripcslashes(string $string): string", stripcslashes)
        .function_static("stripslashes(string $string): string", stripslashes)
        .function_static("str_replace(array|string $search, array|string $replace, array|string $subject, &$count = null): array|string", str_replace)
        .function_static("str_ireplace(array|string $search, array|string $replace, array|string $subject, &$count = null): array|string", str_ireplace)
        .function_static("hebrev(string $string, int $max_chars_per_line = 0): string", hebrev)
        .function_static("nl2br(string $string, bool $use_xhtml = true): string", nl2br)
        .function_static("strip_tags(string $string, array|string|null $allowed_tags = null): string", strip_tags_fn)
        .function_static("str_getcsv(string $string, string $separator = \",\", string $enclosure = \"\\\"\", string $escape = \"\\\\\"): array", str_getcsv)
        .function_static("str_repeat(string $string, int $times): string", str_repeat)
        .function_static("count_chars(string $string, int $mode = 0): array|string", count_chars)
        .function_static("strnatcmp(string $string1, string $string2): int", strnatcmp)
        .function_static("strnatcasecmp(string $string1, string $string2): int", strnatcasecmp)
        .function_static("strcmp(string $string1, string $string2): int", strcmp)
        .function_static("strcasecmp(string $string1, string $string2): int", strcasecmp)
        .function_static("strncmp(string $string1, string $string2, int $length): int", strncmp)
        .function_static("strncasecmp(string $string1, string $string2, int $length): int", strncasecmp)
        .function_static("substr_count(string $haystack, string $needle, int $offset = 0, ?int $length = null): int", substr_count)
        .function_static("str_pad(string $string, int $length, string $pad_string = \" \", int $pad_type = STR_PAD_RIGHT): string", str_pad)
        .function_static("str_rot13(string $string): string", str_rot13)
        .function_static("str_shuffle(string $string): string", str_shuffle)
        .function_static("str_word_count(string $string, int $format = 0, ?string $characters = null): array|int", str_word_count)
        .function_static("str_split(string $string, int $length = 1): array", str_split)
        .function_static("strpbrk(string $string, string $characters): string|false", strpbrk)
        .function_static("substr_compare(string $haystack, string $needle, int $offset, ?int $length = null, bool $case_insensitive = false): int", substr_compare)
        .function_static("utf8_encode(string $string): string", utf8_encode)
        .deprecated("8.2", UTF8_DEPRECATION)
        .function_static("utf8_decode(string $string): string", utf8_decode)
        .deprecated("8.2", UTF8_DEPRECATION);
    for (name, v) in [
        ("STR_PAD_LEFT", transform::STR_PAD_LEFT),
        ("STR_PAD_RIGHT", transform::STR_PAD_RIGHT),
        ("STR_PAD_BOTH", transform::STR_PAD_BOTH),
        ("PATHINFO_DIRNAME", transform::PATHINFO_DIRNAME),
        ("PATHINFO_BASENAME", transform::PATHINFO_BASENAME),
        ("PATHINFO_EXTENSION", transform::PATHINFO_EXTENSION),
        ("PATHINFO_FILENAME", transform::PATHINFO_FILENAME),
        ("PATHINFO_ALL", transform::PATHINFO_ALL),
        ("CHAR_MAX", 127),
    ] {
        m.constant(name, Value::Int(v));
    }
}

#[cfg(test)]
mod tests {
    use super::{implode_valid_utf8, implode_zstr};
    use php_runtime::{PhpRef, Value, ZArray, ZStr};

    /// `implode_zstr` joins as `php_implode` does (strings, ints, a float,
    /// a reference's target) and flags the result exactly as
    /// [`implode_valid_utf8`] says.
    #[test]
    fn implode_joins_and_flags_in_one_pass() {
        let mut vm = php_vm::Vm::new(&php_vm::VmOptions::default(), Box::new(std::io::sink()));
        let valid = |s: &str| {
            let z = ZStr::from(s);
            z.mark_valid_utf8();
            Value::Str(z)
        };
        let raw = |b: &[u8]| Value::Str(ZStr::from(b));
        let by_ref = Value::Reference(PhpRef::new(valid("rr")));
        let cases: Vec<(ZStr, Vec<Value>, &[u8])> = vec![
            (
                ZStr::from(","),
                vec![valid("ab"), valid("cd"), Value::Int(-12)],
                &b"ab,cd,-12"[..],
            ),
            (
                ZStr::from(", "),
                vec![valid("ab"), raw(b"\xff\xfe")],
                &b"ab, \xff\xfe"[..],
            ),
            (
                ZStr::from("\u{e9}"),
                vec![valid("x"), by_ref, Value::Float(1.5)],
                "x\u{e9}rr\u{e9}1.5".as_bytes(),
            ),
            (ZStr::from("-"), vec![Value::Int(7)], &b"7"[..]),
            (ZStr::from("-"), vec![valid("only")], &b"only"[..]),
            (ZStr::from("-"), vec![], &b""[..]),
            (
                ZStr::from("-"),
                vec![Value::Null, Value::Bool(true), valid("z")],
                &b"-1-z"[..],
            ),
            // All strings: the one-allocation path (`implode_strings`).
            (
                ZStr::from(","),
                vec![valid("a"), valid("bc"), valid(""), valid("d")],
                &b"a,bc,,d"[..],
            ),
            (ZStr::from(""), vec![valid("a"), valid("b")], &b"ab"[..]),
            (
                ZStr::from(&b"\xff"[..]),
                vec![valid("a"), valid("b")],
                &b"a\xffb"[..],
            ),
            (
                ZStr::from(" | "),
                vec![valid("x"), raw(b"y\xc3")],
                &b"x | y\xc3"[..],
            ),
        ];
        for (glue, pieces, joined) in cases {
            let arr = ZArray::from_values(pieces);
            let out = implode_zstr(&mut vm, &glue, &arr).unwrap();
            assert_eq!(out.as_bytes(), joined);
            let want = implode_valid_utf8(&glue, &arr);
            assert!(
                out.is_valid_utf8() == want || out.is_interned(),
                "{joined:?}: flag {} want {want}",
                out.is_valid_utf8()
            );
        }
    }

    /// A list with a hole (an unset element) and a reference among strings
    /// joins what is left, as `ZEND_HASH_FOREACH_VAL` + `ZVAL_DEREF` read
    /// it (`/usr/bin/php8.5 -n`: `$a = ['a', 'b', 'c']; unset($a[1]);
    /// implode(',', $a)` is `a,c`).
    #[test]
    fn implode_skips_holes_and_reads_references() {
        let mut vm = php_vm::Vm::new(&php_vm::VmOptions::default(), Box::new(std::io::sink()));
        let s = |v: &str| Value::Str(ZStr::from(v));
        let mut arr = ZArray::from_values([s("a"), s("b"), s("c")]);
        arr.make_mut().remove(&php_runtime::ArrayKey::Int(1));
        let out = implode_zstr(&mut vm, &ZStr::from(","), &arr).unwrap();
        assert_eq!(out.as_bytes(), b"a,c");
        let arr = ZArray::from_values([s("a"), Value::Reference(PhpRef::new(s("r"))), s("c")]);
        let out = implode_zstr(&mut vm, &ZStr::from(","), &arr).unwrap();
        assert_eq!(out.as_bytes(), b"a,r,c");
    }

    fn list(items: Vec<Value>) -> ZArray {
        ZArray::from_values(items)
    }

    /// The `implode` cases of `ext/zend_test/tests/strings_marked_as_utf8.phpt`.
    #[test]
    fn implode_flags_follow_php_implode() {
        let a = || Value::Str(ZStr::from_byte(b'a'));
        let b = || Value::Str(ZStr::from_byte(b'b'));
        let ff = || Value::Str(ZStr::from_byte(0xff));
        let empty = ZStr::empty();
        let bar = ZStr::from_byte(b'|');
        let glue_ff = ZStr::from_byte(0xff);
        assert!(implode_valid_utf8(&empty, &list(vec![a(), b()])));
        assert!(implode_valid_utf8(&bar, &list(vec![a(), b()])));
        assert!(!implode_valid_utf8(&empty, &list(vec![ff(), a(), b()])));
        assert!(!implode_valid_utf8(&empty, &list(vec![a(), b(), ff()])));
        assert!(!implode_valid_utf8(&glue_ff, &list(vec![a(), b()])));
        assert!(implode_valid_utf8(&empty, &list(vec![])));
        assert!(implode_valid_utf8(&glue_ff, &list(vec![])));
        assert!(implode_valid_utf8(&empty, &list(vec![a()])));
        assert!(implode_valid_utf8(&glue_ff, &list(vec![a()])));
        let mixed = list(vec![Value::Int(1), Value::Float(1.0), a()]);
        assert!(implode_valid_utf8(&empty, &mixed));
        let unknown = list(vec![a(), Value::Str(ZStr::from("not known"))]);
        assert!(!implode_valid_utf8(&empty, &unknown));
    }
}
