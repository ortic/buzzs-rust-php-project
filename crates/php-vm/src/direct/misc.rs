// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Direct leaf builtins: date, info, class and other functions.

use super::{str_value, Entry};
use crate::vm::Vm;
use php_bcmath::{BcError, BcMath, FastOp, SmallOut};
use php_date::{api, state as date_state, tz::TzInfo};
use php_runtime::float::{precision_digits, zend_gcvt};
use php_runtime::{ArrayKey, HashTable, Value, ZArray, ZStr};
use php_runtime::{KeyRef, Kind};
use php_stdstr::url;
use std::ops::Range;
use std::sync::Arc;

/// `checkdate(int $month, int $day, int $year)`
/// (ref: `ext/date/php_date.c` `PHP_FUNCTION(checkdate)`).
fn checkdate(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let &[Kind::Int(m), Kind::Int(d), Kind::Int(y)] = php_runtime::Kinds::of(args).as_slice()
    else {
        return None;
    };
    const DAYS: [i64; 12] = [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    let (m, d, y) = (*m, *d, *y);
    if !(1..=32767).contains(&y) || !(1..=12).contains(&m) || d < 1 {
        return Some(Value::Bool(false));
    }
    let leap = y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
    let last = DAYS[usize::try_from(m - 1).ok()?] + i64::from(leap && m == 2);
    Some(Value::Bool(d <= last))
}

/// `hash_equals(string $known, string $user)`
/// (ref: `ext/hash/hash.c` `PHP_FUNCTION(hash_equals)`).
fn hash_equals(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let &[Kind::Str(known), Kind::Str(user)] = php_runtime::Kinds::of(args).as_slice() else {
        return None;
    };
    Some(Value::Bool(php_hash::hash_equals(
        known.as_bytes(),
        user.as_bytes(),
    )))
}

/// `get_debug_type(mixed $value)` of a non-resource
/// (ref: `Zend/zend_builtin_functions.c` `ZEND_FUNCTION(get_debug_type)`).
fn get_debug_type(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let [v] = args else {
        return None;
    };
    let name = match v.kind() {
        Kind::Undef | Kind::Null => "null",
        Kind::Bool(_) => "bool",
        Kind::Int(_) => "int",
        Kind::Float(_) => "float",
        Kind::Str(_) => "string",
        Kind::Array(_) => "array",
        Kind::Object(o) => {
            let c = crate::object::class_of(o);
            if c.flags & crate::class::cflags::ANON == 0 {
                return Some(Value::Str(c.name.clone()));
            }
            let parent = c
                .parent
                .as_ref()
                .map(|p| p.name.to_string_lossy())
                .or_else(|| c.interfaces.first().map(|i| i.name.to_string_lossy()));
            return Some(str_value(
                php_runtime::message::bytes(&format!(
                    "{}@anonymous",
                    parent.unwrap_or_else(|| "class".into())
                ))
                .into_owned(),
            ));
        }
        _ => return None,
    };
    Some(Value::Str(ZStr::from(name)))
}

/// `phpversion()` without an extension name
/// (ref: `ext/standard/info.c` `PHP_FUNCTION(phpversion)`).
fn phpversion(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    args.is_empty()
        .then(|| Value::Str(ZStr::from(crate::PHP_VERSION)))
}

/// `get_error_handler()`
/// (ref: `Zend/zend_builtin_functions.c` `ZEND_FUNCTION(get_error_handler)`).
fn get_error_handler(vm: &Vm, args: &[&Value]) -> Option<Value> {
    if !args.is_empty() {
        return None;
    }
    Some(
        vm.error_handlers
            .last()
            .map_or(Value::Null, |h| h.callback.clone()),
    )
}

/// `get_exception_handler()`
/// (ref: `Zend/zend_builtin_functions.c` `ZEND_FUNCTION(get_exception_handler)`).
fn get_exception_handler(vm: &Vm, args: &[&Value]) -> Option<Value> {
    if !args.is_empty() {
        return None;
    }
    Some(vm.exception_handlers.last().cloned().unwrap_or(Value::Null))
}

/// `get_include_path()` (ref: `ext/standard/basic_functions.c`).
fn get_include_path(vm: &Vm, args: &[&Value]) -> Option<Value> {
    thread_local! {
        /// The string of the last answer, with the INI generation it was
        /// read in: until a directive changes, the same string is handed
        /// out again (`ZVAL_STR_COPY` of the INI entry's value), not built
        /// from the setting at each call.
        static LAST: std::cell::RefCell<Option<(u64, ZStr)>> = const { std::cell::RefCell::new(None) };
    }
    if !args.is_empty() {
        return None;
    }
    let generation = vm.ini.generation();
    if let Some(z) = LAST.with(|c| {
        c.borrow()
            .as_ref()
            .filter(|(g, _)| *g == generation)
            .map(|(_, z)| z.clone())
    }) {
        return Some(Value::Str(z));
    }
    let Some(bytes) = vm.ini.get("include_path") else {
        return Some(Value::Bool(false));
    };
    let z = php_memlimit::persistent(|| ZStr::from(bytes));
    LAST.with(|c| *c.borrow_mut() = Some((generation, z.clone())));
    Some(Value::Str(z))
}

/// The longest result `str_repeat()` builds here: the handler checks the
/// memory limit for a larger one, so only a small one is answered.
const STR_REPEAT_MAX: usize = 256;

/// `str_repeat(string $string, int $times)` of a small result
/// (ref: `ext/standard/string.c` `PHP_FUNCTION(str_repeat)`).
fn str_repeat(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let &[Kind::Str(s), Kind::Int(times)] = php_runtime::Kinds::of(args).as_slice() else {
        return None;
    };
    let times = *times;
    if times < 0 {
        return None;
    }
    if s.is_empty() || times == 0 {
        return Some(Value::Str(ZStr::empty()));
    }
    // One repetition is the input itself (`RETURN_STR_COPY`, php-src
    // master; 8.5 builds a new string).
    if times == 1 {
        return Some(Value::Str(s.clone()));
    }
    let total = s.len().checked_mul(usize::try_from(times).ok()?)?;
    if total > STR_REPEAT_MAX {
        return None;
    }
    let bytes = s.as_bytes();
    // As the C function fills it: a byte with one fill, anything longer by
    // doubling the part written.
    let out = ZStr::build(total, |dst| {
        if let [b] = bytes {
            dst.fill(*b);
            return;
        }
        dst[..bytes.len()].copy_from_slice(bytes);
        let mut done = bytes.len();
        while done < total {
            let n = done.min(total - done);
            dst.copy_within(..n, done);
            done += n;
        }
    });
    if s.is_valid_utf8() {
        out.mark_valid_utf8();
    }
    Some(Value::Str(out))
}

/// The longest operand and the largest scale the `bc*()` functions answer
/// here (a larger one is the handler's, which checks the memory limit).
const BC_MAX_LEN: usize = 256;
const BC_MAX_SCALE: i64 = 1000;
/// `bcpow()`: the longest base and exponent answered (the result has at
/// most `32 * 99` digits).
const BC_POW_BASE_LEN: usize = 32;
const BC_POW_EXPO_LEN: usize = 2;

/// An operand's bytes: a string (an int would be a `TypeError` under
/// `strict_types`).
fn bc_operand(v: &Value) -> Option<&[u8]> {
    match v.kind() {
        Kind::Str(s) => Some(s.as_bytes()).filter(|b| b.len() <= BC_MAX_LEN),
        _ => None,
    }
}

/// The `$scale` argument: absent or `null` is `bcmath.scale`.
fn bc_scale(vm: &Vm, arg: Option<&&Value>) -> Option<i64> {
    match arg.map(|v| v.kind()) {
        Some(Kind::Int(s)) => Some(*s),
        None | Some(Kind::Null) => Some(vm.ini_long("bcmath.scale")),
        _ => None,
    }
    .filter(|s| (0..=BC_MAX_SCALE).contains(s))
}

fn bc_state(scale: i64) -> BcMath {
    let mut bc = BcMath::new();
    bc.set_ini_scale(scale);
    bc
}

fn bc_string(r: Result<String, BcError>) -> Option<Value> {
    r.ok().map(|s| str_value(s.into_bytes()))
}

/// A fast-path result, written in place at its exact length.
#[inline]
fn bc_small(o: &SmallOut) -> Value {
    Value::Str(ZStr::build(o.len(), |b| o.write_to(b)))
}

type BcBinary = fn(&BcMath, &[u8], &[u8], Option<i64>) -> Result<String, BcError>;

/// Shared body of `bcadd()` and the like: two operands and a scale. Small
/// operands take the allocation-free path; the general one answers only
/// operands within `max_len` and `max_len_b` bytes.
#[inline]
fn bc_binary(
    vm: &Vm,
    args: &[&Value],
    op: FastOp,
    f: BcBinary,
    max_len: usize,
    max_len_b: usize,
) -> Option<Value> {
    if !(2..=3).contains(&args.len()) {
        return None;
    }
    let scale = bc_scale(vm, args.get(2))?;
    let a = bc_operand(args[0])?;
    let b = bc_operand(args[1])?;
    if let Some(o) = BcMath::new().fast_binary(op, a, b, Some(scale)) {
        return Some(bc_small(&o));
    }
    if a.len() > max_len || b.len() > max_len_b {
        return None;
    }
    bc_string(f(&bc_state(scale), a, b, Some(scale)))
}

/// `bcadd(string $num1, string $num2, ?int $scale = null)`
/// (ref: `ext/bcmath/bcmath.c` `PHP_FUNCTION(bcadd)`).
fn bcadd(vm: &Vm, args: &[&Value]) -> Option<Value> {
    bc_binary(vm, args, FastOp::Add, BcMath::bcadd, BC_MAX_LEN, BC_MAX_LEN)
}

/// `bcsub(string $num1, string $num2, ?int $scale = null)`.
fn bcsub(vm: &Vm, args: &[&Value]) -> Option<Value> {
    bc_binary(vm, args, FastOp::Sub, BcMath::bcsub, BC_MAX_LEN, BC_MAX_LEN)
}

/// `bcmul(string $num1, string $num2, ?int $scale = null)`.
fn bcmul(vm: &Vm, args: &[&Value]) -> Option<Value> {
    bc_binary(vm, args, FastOp::Mul, BcMath::bcmul, BC_MAX_LEN, BC_MAX_LEN)
}

/// `bcdiv(string $num1, string $num2, ?int $scale = null)`.
fn bcdiv(vm: &Vm, args: &[&Value]) -> Option<Value> {
    bc_binary(vm, args, FastOp::Div, BcMath::bcdiv, BC_MAX_LEN, BC_MAX_LEN)
}

/// `bcmod(string $num1, string $num2, ?int $scale = null)`.
fn bcmod(vm: &Vm, args: &[&Value]) -> Option<Value> {
    bc_binary(vm, args, FastOp::Mod, BcMath::bcmod, BC_MAX_LEN, BC_MAX_LEN)
}

/// `bcpow(string $num, string $exponent, ?int $scale = null)` of a small
/// result.
fn bcpow(vm: &Vm, args: &[&Value]) -> Option<Value> {
    bc_binary(
        vm,
        args,
        FastOp::Pow,
        BcMath::bcpow,
        BC_POW_BASE_LEN,
        BC_POW_EXPO_LEN,
    )
}

/// `bcsqrt(string $num, ?int $scale = null)`.
fn bcsqrt(vm: &Vm, args: &[&Value]) -> Option<Value> {
    if !(1..=2).contains(&args.len()) {
        return None;
    }
    let scale = bc_scale(vm, args.get(1))?;
    let n = bc_operand(args[0])?;
    if let Some(o) = BcMath::new().fast_sqrt(n, Some(scale)) {
        return Some(bc_small(&o));
    }
    bc_string(bc_state(scale).bcsqrt(n, Some(scale)))
}

/// `bccomp(string $num1, string $num2, ?int $scale = null)`.
fn bccomp(vm: &Vm, args: &[&Value]) -> Option<Value> {
    if !(2..=3).contains(&args.len()) {
        return None;
    }
    let scale = bc_scale(vm, args.get(2))?;
    let a = bc_operand(args[0])?;
    let b = bc_operand(args[1])?;
    if let Some(r) = BcMath::new().fast_bccomp(a, b, Some(scale)) {
        return Some(Value::Int(r));
    }
    let r = bc_state(scale).bccomp(a, b, Some(scale)).ok()?;
    Some(Value::Int(r))
}

/// `bcscale()` without a new scale: the current `bcmath.scale`.
fn bcscale(vm: &Vm, args: &[&Value]) -> Option<Value> {
    if matches!(args, [] | [_]) && args.first().is_none_or(|v| v.is_null()) {
        Some(Value::Int(
            bc_state(vm.ini_long("bcmath.scale")).default_scale(),
        ))
    } else {
        None
    }
}

/// `bcpowmod(string $num, string $exponent, string $modulus, ?int $scale = null)`
/// of small operands.
fn bcpowmod(vm: &Vm, args: &[&Value]) -> Option<Value> {
    if !(3..=4).contains(&args.len()) {
        return None;
    }
    let scale = bc_scale(vm, args.get(3))?;
    let n = bc_operand(args[0])?;
    let e = bc_operand(args[1])?;
    let m = bc_operand(args[2])?;
    if let Some(o) = BcMath::new().fast_powmod(n, e, m, Some(scale)) {
        return Some(bc_small(&o));
    }
    if n.len() > 64 || e.len() > 64 || m.len() > 64 {
        return None;
    }
    bc_string(bc_state(scale).bcpowmod(n, e, m, Some(scale)))
}

/// The deepest array nesting `serialize()` answers here (its handler
/// guards the native stack).
const SERIALIZE_DEPTH: usize = 16;

/// The longest result `serialize()` builds here.
const SERIALIZE_MAX: usize = 1 << 16;

/// Appends `prefix`, the decimal digits of `n` and `suffix` (at most 2 + 20
/// + 2 bytes). The pieces are written into a fixed stack buffer that is
/// appended whole and cut back to its length: one copy of a known size,
/// where appending each piece called `memcpy`.
#[allow(clippy::inline_always)]
#[inline(always)]
fn put_num(buf: &mut Vec<u8>, prefix: &[u8], n: i64, suffix: &[u8]) {
    let mut tmp = [0u8; 32];
    let mut at = 0;
    for &b in prefix {
        tmp[at] = b;
        at += 1;
    }
    if n < 0 {
        tmp[at] = b'-';
        at += 1;
    }
    let mut u = n.unsigned_abs();
    let end = at + u.checked_ilog10().map_or(1, |l| l as usize + 1);
    let mut i = end;
    loop {
        i -= 1;
        #[allow(clippy::cast_possible_truncation)]
        let digit = (u % 10) as u8;
        tmp[i] = b'0' + digit;
        u /= 10;
        if u == 0 {
            break;
        }
    }
    at = end;
    for &b in suffix {
        tmp[at] = b;
        at += 1;
    }
    let start = buf.len();
    buf.extend_from_slice(&tmp);
    buf.truncate(start + at);
}

#[allow(clippy::inline_always)]
#[inline(always)]
fn put_len(buf: &mut Vec<u8>, prefix: &[u8], n: usize, suffix: &[u8]) {
    put_num(buf, prefix, i64::try_from(n).unwrap_or(i64::MAX), suffix);
}

fn put_string(buf: &mut Vec<u8>, s: &[u8]) {
    put_len(buf, b"s:", s.len(), b":\"");
    buf.extend_from_slice(s);
    buf.extend_from_slice(b"\";");
}

/// One value of `serialize()`'s output: null, booleans, integers, floats,
/// strings and arrays of them (`None` for any other, a reference too).
fn serialize_value(vm: &Vm, buf: &mut Vec<u8>, v: &Value, depth: usize) -> Option<()> {
    if buf.len() > SERIALIZE_MAX {
        return None;
    }
    match v.kind() {
        Kind::Undef | Kind::Null => buf.extend_from_slice(b"N;"),
        Kind::Bool(false) => buf.extend_from_slice(b"b:0;"),
        Kind::Bool(true) => buf.extend_from_slice(b"b:1;"),
        Kind::Int(i) => put_num(buf, b"i:", *i, b";"),
        Kind::Float(f) => {
            let p = precision_digits(vm.ini_long("serialize_precision"));
            buf.extend_from_slice(b"d:");
            buf.extend_from_slice(zend_gcvt(*f, p, b'.', b'E').as_bytes());
            buf.push(b';');
        }
        Kind::Str(s) => put_string(buf, s.as_bytes()),
        Kind::Array(a) => {
            if depth >= SERIALIZE_DEPTH {
                return None;
            }
            put_len(buf, b"a:", a.len(), b":{");
            for (k, e) in a {
                match k.kind() {
                    KeyRef::Int(i) => put_num(buf, b"i:", *i, b";"),
                    KeyRef::Str(s) => put_string(buf, s.as_bytes()),
                }
                serialize_value(vm, buf, e, depth + 1)?;
            }
            buf.push(b'}');
        }
        _ => return None,
    }
    Some(())
}

/// `serialize(mixed $value)` of scalars and arrays of them
/// (ref: `ext/standard/var.c` `php_var_serialize_intern()`); no object or
/// reference is met, so no back-reference table is needed.
fn serialize(vm: &Vm, args: &[&Value]) -> Option<Value> {
    let [v] = args else {
        return None;
    };
    // The result is built in a buffer kept between calls, so growing it
    // costs nothing once it has reached the size of the usual result.
    // The kept buffer is persistent memory (it outlives the call, which C's
    // `smart_str` does not, so `memory_get_usage()` must not count it); one
    // that had to grow (request memory) is dropped after the call.
    let mut buf = SERIALIZE_BUF.with(|c| std::mem::take(&mut *c.borrow_mut()));
    if buf.capacity() == 0 {
        buf = php_memlimit::persistent(|| Vec::with_capacity(SERIALIZE_KEEP));
    }
    buf.clear();
    let done = serialize_value(vm, &mut buf, v, 0).is_some();
    let out = done.then(|| Value::Str(ZStr::from(&buf)));
    if buf.capacity() == SERIALIZE_KEEP {
        SERIALIZE_BUF.with(|c| *c.borrow_mut() = buf);
    }
    out
}

/// The size of the buffer [`serialize`] keeps for its next call.
const SERIALIZE_KEEP: usize = 4096;

thread_local! {
    static SERIALIZE_BUF: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// The longest URL `parse_url()` answers here.
const PARSE_URL_MAX: usize = 2048;

thread_local! {
    /// The keys of `parse_url()`'s array, in the order the components are
    /// added, hashed once.
    static URL_KEYS: [ZStr; 8] = php_memlimit::outside_request(|| {
        [
            "scheme", "host", "port", "user", "pass", "path", "query", "fragment",
        ]
        .map(ZStr::from)
    });
}

/// The array `parse_url()` returns: the present components in order,
/// each copied once out of the URL.
fn url_array(u: &ZStr, p: &url::UrlSpans) -> Value {
    let mut t = HashTable::new();
    URL_KEYS.with(|keys| {
        let text = |r: &Option<Range<usize>>| r.clone().map(|r| url_text(u, r));
        let port = p.port.map(|n| Value::Int(i64::from(n)));
        let parts = [
            text(&p.scheme),
            text(&p.host),
            port,
            text(&p.user),
            text(&p.pass),
            text(&p.path),
            text(&p.query),
            text(&p.fragment),
        ];
        for (key, part) in keys.iter().zip(parts) {
            if let Some(v) = part {
                t.add_new_str(key.clone(), v);
            }
        }
    });
    Value::Array(ZArray::from_table(t))
}

/// The component of `u` at `r`, its control characters replaced
/// (`php_replace_controlchars()`): copied once, or `u` itself when it is
/// all of it.
fn url_text(u: &ZStr, r: Range<usize>) -> Value {
    let b = &u.as_bytes()[r];
    Value::Str(if url::has_controlchars(b) {
        ZStr::from_slice_mapped(b, url::replace_controlchars_in)
    } else if b.len() == u.len() {
        u.clone()
    } else {
        ZStr::from(b)
    })
}

/// `long2ip(int $ip)`: the low 32 bits as a dotted quad (ref:
/// `ext/standard/basic_functions.c` `PHP_FUNCTION(long2ip)`, `inet_ntop`).
fn long2ip(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let &[Kind::Int(ip)] = php_runtime::Kinds::of(args).as_slice() else {
        return None;
    };
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let v = *ip as u32;
    Some(dotted_quad(v.to_be_bytes()))
}

/// `inet_ntop(string $ip)` of a four-byte (IPv4) address: what
/// `inet_ntop(AF_INET, ...)` writes. Sixteen bytes (IPv6) and other
/// lengths are the framed call's.
fn inet_ntop(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let &[Kind::Str(ip)] = php_runtime::Kinds::of(args).as_slice() else {
        return None;
    };
    let &[a, b, c, d] = ip.as_bytes() else {
        return None;
    };
    Some(dotted_quad([a, b, c, d]))
}

/// The four octets as `a.b.c.d`, in decimal.
fn dotted_quad(octets: [u8; 4]) -> Value {
    let mut buf = [0u8; 15];
    let mut n = 0;
    for (i, b) in octets.into_iter().enumerate() {
        if i > 0 {
            buf[n] = b'.';
            n += 1;
        }
        if b >= 100 {
            buf[n] = b'0' + b / 100;
            n += 1;
        }
        if b >= 10 {
            buf[n] = b'0' + b / 10 % 10;
            n += 1;
        }
        buf[n] = b'0' + b % 10;
        n += 1;
    }
    Value::Str(ZStr::from(&buf[..n]))
}

/// `parse_url(string $url, int $component = -1)`
/// (ref: `ext/standard/url.c` `PHP_FUNCTION(parse_url)`); an unknown
/// component is the framed call's `ValueError`.
fn parse_url(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let (u, component) = match *php_runtime::Kinds::of(args).as_slice() {
        [Kind::Str(u)] => (u, -1),
        [Kind::Str(u), Kind::Int(c)] => (u, *c),
        _ => return None,
    };
    if u.len() > PARSE_URL_MAX {
        return None;
    }
    let Some(spans) = url::parse_url_spans(u.as_bytes()) else {
        return Some(Value::Bool(false));
    };
    if component <= -1 {
        return Some(url_array(u, &spans));
    }
    Some(match url::UrlComponent::from_i64(component)? {
        url::UrlComponent::Port => spans.port.map_or(Value::Null, |n| Value::Int(i64::from(n))),
        c => spans.range(c).map_or(Value::Null, |r| url_text(u, r)),
    })
}

/// `is_a()` / `is_subclass_of()` of an object, or of the name of a loaded
/// class, or of a name no autoloader can answer (another name is looked up,
/// and autoloaded, by the framed call; a string where `$allow_string` is
/// false is its deprecation)
/// (ref: `Zend/zend_builtin_functions.c` `is_a_impl()`).
fn is_a_object(vm: &Vm, args: &[&Value], subclass_only: bool) -> Option<Value> {
    let (first, Kind::Str(target)) = (args.first().copied()?.kind(), args.get(1).copied()?.kind())
    else {
        return None;
    };
    if args.len() > 3 {
        return None;
    }
    let allow_string = match args.get(2).map(|v| v.kind()) {
        None => subclass_only,
        Some(Kind::Bool(b)) => *b,
        Some(_) => return None,
    };
    let named;
    let cls = match first {
        Kind::Object(o) => crate::object::class_of(o),
        Kind::Str(name) if allow_string => {
            let Some(c) = vm.find_class_named(name) else {
                let bytes = name.as_bytes();
                let bytes = bytes.strip_prefix(b"\\").unwrap_or(bytes);
                if vm.autoloaders.is_empty()
                    && Vm::installing_is_empty()
                    && crate::classlink::unlinked_decl(bytes).is_none()
                {
                    return Some(Value::Bool(false));
                }
                return None;
            };
            named = c;
            &named
        }
        _ => return None,
    };
    let Some(t) = vm.find_class(target.as_bytes()) else {
        return Some(Value::Bool(false));
    };
    if subclass_only && std::ptr::eq(std::rc::Rc::as_ptr(cls), std::rc::Rc::as_ptr(&t)) {
        return Some(Value::Bool(false));
    }
    Some(Value::Bool(cls.is_subclass_of(&t)))
}

fn is_a(vm: &Vm, args: &[&Value]) -> Option<Value> {
    is_a_object(vm, args, false)
}

fn is_subclass_of(vm: &Vm, args: &[&Value]) -> Option<Value> {
    is_a_object(vm, args, true)
}

// ---------------------------------------------------------------------------
// ext/date: the procedural functions of the default timezone
// ---------------------------------------------------------------------------

/// The longest format the date functions answer: the handler's result is
/// at most a few dozen bytes per format character.
const DATE_FORMAT_MAX: usize = 256;

/// The default timezone (`get_timezone_info()`).
fn default_tz(vm: &Vm) -> Option<Arc<TzInfo>> {
    date_state::default_tz_at(vm.ini.generation(), || vm.ini.get("date.timezone"))
}

/// The optional `?int $timestamp` argument `n`: the sent integer, now
/// when it is omitted or null, `None` for any other value.
fn date_ts(args: &[&Value], n: usize) -> Option<i64> {
    match args.get(n).map(|v| v.kind()) {
        None | Some(Kind::Null) => Some(date_state::php_time()),
        Some(Kind::Int(i)) => Some(*i),
        Some(_) => None,
    }
}

/// A `php-date` result tree as a PHP value.
fn date_value(v: &api::Value) -> Value {
    match v {
        api::Value::Null => Value::Null,
        api::Value::Bool(b) => Value::Bool(*b),
        api::Value::Int(i) => Value::Int(*i),
        api::Value::Float(f) => Value::Float(*f),
        api::Value::Str(s) => Value::Str(ZStr::from(s.as_str())),
        api::Value::Array(items) => {
            let mut a = ZArray::new();
            let t = a.make_mut();
            for (k, v) in items {
                let key = match k {
                    api::Key::Int(i) => ArrayKey::Int(*i),
                    api::Key::Str(s) => ArrayKey::Str(ZStr::from(s.as_str())),
                };
                t.insert(key, date_value(v));
            }
            Value::Array(a)
        }
    }
}

/// The format argument of `date()`, `gmdate()` and `idate()`.
fn date_format<'a>(args: &[&'a Value]) -> Option<&'a ZStr> {
    match args.first().map(|v| v.kind()) {
        Some(Kind::Str(f)) if f.len() <= DATE_FORMAT_MAX => Some(f),
        _ => None,
    }
}

/// `date_default_timezone_get()`
/// (ref: `ext/date/php_date.c` `PHP_FUNCTION(date_default_timezone_get)`).
fn date_default_timezone_get(vm: &Vm, args: &[&Value]) -> Option<Value> {
    if !args.is_empty() {
        return None;
    }
    let tz = default_tz(vm)?;
    Some(Value::Str(ZStr::from(tz.name.as_str())))
}

/// `date(string $format, ?int $timestamp = null)`
/// (ref: `ext/date/php_date.c` `PHP_FUNCTION(date)`).
fn date(vm: &Vm, args: &[&Value]) -> Option<Value> {
    if args.len() > 2 {
        return None;
    }
    let format = date_format(args)?;
    let ts = date_ts(args, 1)?;
    let tz = default_tz(vm)?;
    Some(str_value(api::date(format.as_bytes(), ts, &tz)))
}

/// `gmdate(string $format, ?int $timestamp = null)`
/// (ref: `ext/date/php_date.c` `PHP_FUNCTION(gmdate)`).
fn gmdate(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    if args.len() > 2 {
        return None;
    }
    let format = date_format(args)?;
    let ts = date_ts(args, 1)?;
    Some(str_value(api::gmdate(format.as_bytes(), ts)))
}

/// `idate(string $format, ?int $timestamp = null)` of a recognized format
/// (ref: `ext/date/php_date.c` `PHP_FUNCTION(idate)`).
fn idate(vm: &Vm, args: &[&Value]) -> Option<Value> {
    if args.len() > 2 {
        return None;
    }
    let format = date_format(args)?;
    let ts = date_ts(args, 1)?;
    let tz = default_tz(vm)?;
    api::idate(format.as_bytes(), ts, &tz).ok().map(Value::Int)
}

/// `mktime()` / `gmmktime()` of integer (or null) arguments
/// (ref: `ext/date/php_date.c` `php_mktime()`).
fn mktime_of(vm: &Vm, args: &[&Value], gmt: bool) -> Option<Value> {
    let Some((Kind::Int(hour), rest)) = args.split_first().map(|(h, r)| (h.kind(), r)) else {
        return None;
    };
    if rest.len() > 5 {
        return None;
    }
    let mut parts = [None; 5];
    for (slot, v) in parts.iter_mut().zip(rest) {
        *slot = match v.kind() {
            Kind::Int(i) => Some(*i),
            Kind::Undef | Kind::Null => None,
            _ => return None,
        };
    }
    let tz = if gmt { None } else { Some(default_tz(vm)?) };
    let [min, sec, mon, day, year] = parts;
    Some(Value::Int(api::mktime(
        *hour,
        min,
        sec,
        mon,
        day,
        year,
        date_state::php_time(),
        tz.as_ref(),
    )))
}

/// `mktime()` (ref: `ext/date/php_date.c` `PHP_FUNCTION(mktime)`).
fn mktime(vm: &Vm, args: &[&Value]) -> Option<Value> {
    mktime_of(vm, args, false)
}

/// `gmmktime()` (ref: `ext/date/php_date.c` `PHP_FUNCTION(gmmktime)`).
fn gmmktime(vm: &Vm, args: &[&Value]) -> Option<Value> {
    mktime_of(vm, args, true)
}

/// `localtime(?int $timestamp = null, bool $associative = false)`
/// (ref: `ext/date/php_date.c` `PHP_FUNCTION(localtime)`).
fn localtime(vm: &Vm, args: &[&Value]) -> Option<Value> {
    if args.len() > 2 {
        return None;
    }
    let assoc = match args.get(1).map(|v| v.kind()) {
        None => false,
        Some(Kind::Bool(b)) => *b,
        Some(_) => return None,
    };
    let ts = date_ts(args, 0)?;
    let tz = default_tz(vm)?;
    let Some(f) = api::localtime_fields(ts, &tz) else {
        return Some(date_value(&api::localtime(ts, &tz, assoc)));
    };
    let vals = f.map(Value::Int);
    if !assoc {
        return Some(Value::Array(ZArray::from_list_sized(9, vals)));
    }
    let mut table = LOCALTIME_TEMPLATE.with(Clone::clone);
    for (slot, v) in table.values_mut().zip(vals) {
        slot.set(v);
    }
    Some(Value::Array(ZArray::from_table(table)))
}

/// `getdate(?int $timestamp = null)`
/// (ref: `ext/date/php_date.c` `PHP_FUNCTION(getdate)`).
fn getdate(vm: &Vm, args: &[&Value]) -> Option<Value> {
    if args.len() > 1 {
        return None;
    }
    let ts = date_ts(args, 0)?;
    let tz = default_tz(vm)?;
    let Some(f) = api::getdate_fields(ts, &tz) else {
        return Some(date_value(&api::getdate(ts, &tz)));
    };
    let mut table = GETDATE_TEMPLATE.with(Clone::clone);
    let (wd, mon) = (api::weekday_name(f[4]), api::month_name(f[5]));
    let [sec, min, hour, mday, wday, mon_n, year, yday] = f;
    let vals = [
        Value::Int(sec),
        Value::Int(min),
        Value::Int(hour),
        Value::Int(mday),
        Value::Int(wday),
        Value::Int(mon_n),
        Value::Int(year),
        Value::Int(yday),
        Value::Str(ZStr::from(wd)),
        Value::Str(ZStr::from(mon)),
        Value::Int(ts),
    ];
    for (slot, v) in table.values_mut().zip(vals) {
        slot.set(v);
    }
    Some(Value::Array(ZArray::from_table(table)))
}

thread_local! {
    /// The nine keys of `localtime($ts, true)`'s result, all `null`: cloned
    /// and filled per call.
    static LOCALTIME_TEMPLATE: HashTable = {
        let mut t = HashTable::with_capacity_mixed(9);
        for k in [
            "tm_sec", "tm_min", "tm_hour", "tm_mday", "tm_mon", "tm_year", "tm_wday", "tm_yday",
            "tm_isdst",
        ] {
            t.insert_str_raw(ZStr::from(k), Value::Null);
        }
        t
    };
}

thread_local! {
    /// The eleven entries of `getdate()`'s result, all `null`: cloned and
    /// filled per call instead of inserting each key.
    static GETDATE_TEMPLATE: HashTable = {
        let mut t = HashTable::with_capacity_mixed(11);
        for k in [
            "seconds", "minutes", "hours", "mday", "wday", "mon", "year", "yday", "weekday",
            "month",
        ] {
            t.insert_str_raw(ZStr::from(k), Value::Null);
        }
        t.insert_int(0, Value::Null);
        t
    };
}

pub(super) const ENTRIES: &[Entry] = &[
    (b"checkdate", checkdate),
    (b"hash_equals", hash_equals),
    (b"get_debug_type", get_debug_type),
    (b"phpversion", phpversion),
    (b"get_error_handler", get_error_handler),
    (b"get_exception_handler", get_exception_handler),
    (b"get_include_path", get_include_path),
    (b"str_repeat", str_repeat),
    (b"bcadd", bcadd),
    (b"bcsub", bcsub),
    (b"bcmul", bcmul),
    (b"bcdiv", bcdiv),
    (b"bcmod", bcmod),
    (b"bcpow", bcpow),
    (b"bcsqrt", bcsqrt),
    (b"bccomp", bccomp),
    (b"bcpowmod", bcpowmod),
    (b"bcscale", bcscale),
    (b"serialize", serialize),
    (b"parse_url", parse_url),
    (b"is_a", is_a),
    (b"is_subclass_of", is_subclass_of),
    (b"date_default_timezone_get", date_default_timezone_get),
    (b"long2ip", long2ip),
    (b"inet_ntop", inet_ntop),
    (b"date", date),
    (b"gmdate", gmdate),
    (b"idate", idate),
    (b"mktime", mktime),
    (b"gmmktime", gmmktime),
    (b"localtime", localtime),
    (b"getdate", getdate),
];
