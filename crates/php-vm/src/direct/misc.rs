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
    let z = php_memlimit::cached(|| {
        LAST.with(|c| drop(c.take()));
        ZStr::from(bytes)
    });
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

/// Deepest container (`Array`/`Object`) nesting the direct `serialize()` fast
/// path answers before bailing cleanly to the framed serializer (which enforces
/// the real native call-stack limit and preserves exact `Error` stack traces).
const SERIALIZE_DEPTH: usize = 128;

/// Maximum number of distinct objects tracked inline on the stack before
/// bailing to the framed serializer's `var_hash`.
const SERIALIZE_MAX_OBJS: usize = 8;

/// Maximum number of simultaneously active shared (`rc > 1`) arrays tracked
/// on the stack for cycle detection before bailing to the framed serializer.
const SERIALIZE_MAX_ACTIVE_ARRAYS: usize = 16;

/// Formats `prefix`, the unsigned decimal digits of `u`, and `suffix` into
/// `tmp` (at most 2 + 20 + 2 = 24 bytes <= 32).
#[allow(clippy::inline_always)]
#[inline(always)]
fn ser_fmt_unum<'a>(tmp: &'a mut [u8; 32], prefix: &[u8], mut u: u64, suffix: &[u8]) -> &'a [u8] {
    let mut at = 0;
    for &b in prefix {
        tmp[at] = b;
        at += 1;
    }
    if u < 10 {
        #[allow(clippy::cast_possible_truncation)]
        {
            tmp[at] = b'0' + u as u8;
        }
        at += 1;
    } else if u < 100 {
        #[allow(clippy::cast_possible_truncation)]
        {
            tmp[at] = b'0' + (u / 10) as u8;
            tmp[at + 1] = b'0' + (u % 10) as u8;
        }
        at += 2;
    } else {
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
    }
    for &b in suffix {
        tmp[at] = b;
        at += 1;
    }
    &tmp[..at]
}

/// Formats `prefix`, the signed decimal digits of `n`, and `suffix` into `tmp`
/// (at most 2 + 1 + 19 + 2 = 24 bytes <= 32).
#[allow(clippy::inline_always)]
#[inline(always)]
fn ser_fmt_num<'a>(tmp: &'a mut [u8; 32], prefix: &[u8], n: i64, suffix: &[u8]) -> &'a [u8] {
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
    if u < 10 {
        #[allow(clippy::cast_possible_truncation)]
        {
            tmp[at] = b'0' + u as u8;
        }
        at += 1;
    } else if u < 100 {
        #[allow(clippy::cast_possible_truncation)]
        {
            tmp[at] = b'0' + (u / 10) as u8;
            tmp[at + 1] = b'0' + (u % 10) as u8;
        }
        at += 2;
    } else {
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
    }
    for &b in suffix {
        tmp[at] = b;
        at += 1;
    }
    &tmp[..at]
}

/// Ensures `buf` has spare capacity for `additional` bytes, bailing cleanly
/// (`None`) if growing would approach `memory_limit`.
#[allow(clippy::inline_always)]
#[inline(always)]
fn ser_ensure_cap(buf: &mut php_runtime::string::ZStrBuilder, additional: usize) -> Option<()> {
    if additional <= buf.capacity() - buf.len() {
        return Some(());
    }
    ser_grow_checked(buf, additional)
}

#[cold]
#[inline(never)]
fn ser_grow_checked(buf: &mut php_runtime::string::ZStrBuilder, additional: usize) -> Option<()> {
    let need = buf.len().checked_add(additional)?;
    let old = if buf.capacity() == 0 {
        0
    } else {
        buf.capacity().saturating_add(25)
    };
    let want = need
        .saturating_add(25)
        .max(old.saturating_add(old / 2))
        .max(64);
    // `ZStrBuilder::grow_by` rounds up to a size class (<= ~1.25x `want`).
    let check = want.saturating_add(want / 3).saturating_add(64);
    if !php_memlimit::would_fit(check) {
        return None;
    }
    buf.reserve(additional);
    if php_memlimit::is_pending() {
        return None;
    }
    Some(())
}

/// Inherited `ZEND_ACC_NOT_SERIALIZABLE` or anonymous class check, mirroring
/// `builtins::serial::not_serializable`.
#[inline]
fn ser_not_serializable(cls: &std::rc::Rc<crate::class::Class>) -> bool {
    let mut cur = Some(cls);
    while let Some(k) = cur {
        if k.flags & (crate::class::cflags::NOT_SERIALIZABLE | crate::class::cflags::ANON) != 0 {
            return true;
        }
        cur = k.parent.as_ref();
    }
    false
}

/// Direct acyclic `serialize()` writer directly into [`php_runtime::string::ZStrBuilder`]
/// (mirroring `builtins/serial/direct.rs` for `unserialize()`).
///
/// # Observability invariants guarded
/// - **Outer `var_hash` sharing (bug #79031):** bails immediately when
///   [`crate::builtins::serial::is_active`] is true (`BG(serialize).level > 0`
///   without `BG(serialize_lock)`), e.g. inside `Serializable::serialize()`.
/// - **`serialize_precision`:** hoisted once from `vm.serialize_precision`
///   (no user PHP code runs on this path, so INI cannot change mid-call).
/// - **`memory_limit`:** every buffer allocation/growth checks
///   `php_memlimit::would_fit` before growing and bails cleanly (`None`) without
///   recording a violation, leaving exact OOM reporting to framed `serialize()`.
/// - **Native stack & depth:** `vm.native_stack_exhausted_cached() != Some(false)`
///   and `depth >= SERIALIZE_DEPTH` are checked on `Array`/`Object` recursion
///   (never on leaf scalars), bailing so exact `Error` stack traces are kept.
/// - **References & back-references (`R:`/`r:`):** root `Kind::Reference` bails;
///   nested `rc == 1` references unwrap to plain values (matching C's
///   `Z_REFCOUNT_P(data) == 1`); nested `rc >= 2` references bail for `R:`;
///   every visited object handle is recorded in `seen_objs` (never popped, so
///   sibling repeats and cycles bail for `r:`, even when `o.refcount() == 1`
///   inside a shared array), and >8 distinct objects or handle `0` bail;
///   active shared (`!is_uncounted() && refcount() > 1`) arrays are tracked on
///   the stack so array cycles (`$a = [&$a]` -> `N;`, multi-hop -> stack error)
///   bail cleanly.
/// - **Object eligibility & `oflags::PROPS_TABLE`:** only plain objects without
///   `not_serializable`, enum, `__PHP_Incomplete_Class`, `InternalKind`,
///   `ClassHooks`, `__serialize`, `Serializable`, `__sleep`, `oflags::LAZY`,
///   `STALE_PROPS`, `PROP_ORDER`, `EXTRA`, `TAIL_STATE`, `INLINE_NATIVE`,
///   property hooks, virtual properties, or static properties are answered.
///   Declared properties are serialized directly from `cls.props` + `slots`
///   (skipping `Kind::Undef`, mangling private/protected keys inline) followed
///   by `dynamic`, without materializing `zobj->properties` (matching C's
///   `var.c` fast path) and without cloning collectable handles (zero spurious
///   GC roots in `gc_status()['roots']`).
struct DirectSer<'a> {
    vm: &'a Vm,
    buf: php_runtime::string::ZStrBuilder,
    precision: i32,
    depth: usize,
    seen_objs: [u32; SERIALIZE_MAX_OBJS],
    seen_objs_len: usize,
    active_arrays: [usize; SERIALIZE_MAX_ACTIVE_ARRAYS],
    active_arrays_len: usize,
}

impl DirectSer<'_> {
    #[inline]
    fn push_bytes(&mut self, b: &[u8]) -> Option<()> {
        ser_ensure_cap(&mut self.buf, b.len())?;
        self.buf.push_bytes(b);
        Some(())
    }

    #[inline]
    fn push_byte(&mut self, b: u8) -> Option<()> {
        ser_ensure_cap(&mut self.buf, 1)?;
        self.buf.push(b);
        Some(())
    }

    #[inline]
    fn put_num(&mut self, prefix: &[u8], n: i64, suffix: &[u8]) -> Option<()> {
        let mut tmp = [0u8; 32];
        let bytes = ser_fmt_num(&mut tmp, prefix, n, suffix);
        self.push_bytes(bytes)
    }

    #[inline]
    fn put_unum(&mut self, prefix: &[u8], u: u64, suffix: &[u8]) -> Option<()> {
        let mut tmp = [0u8; 32];
        let bytes = ser_fmt_unum(&mut tmp, prefix, u, suffix);
        self.push_bytes(bytes)
    }

    #[inline]
    fn put_len(&mut self, prefix: &[u8], n: usize, suffix: &[u8]) -> Option<()> {
        self.put_unum(prefix, u64::try_from(n).unwrap_or(u64::MAX), suffix)
    }

    #[inline]
    fn put_string(&mut self, s: &[u8]) -> Option<()> {
        let mut tmp = [0u8; 32];
        let hdr = ser_fmt_unum(
            &mut tmp,
            b"s:",
            u64::try_from(s.len()).unwrap_or(u64::MAX),
            b":\"",
        );
        let total = hdr.len().checked_add(s.len())?.checked_add(2)?;
        ser_ensure_cap(&mut self.buf, total)?;
        self.buf.push_bytes(hdr);
        self.buf.push_bytes(s);
        self.buf.push_bytes(b"\";");
        Some(())
    }

    #[inline]
    fn put_key(&mut self, k: &ArrayKey) -> Option<()> {
        match k.kind() {
            KeyRef::Int(i) => self.put_num(b"i:", *i, b";"),
            KeyRef::Str(s) => self.put_string(s.as_bytes()),
        }
    }

    #[inline]
    fn put_float(&mut self, f: f64) -> Option<()> {
        if self.precision != 0 && self.precision <= 17 {
            let mut dbuf = php_runtime::float::DoubleBuf::new();
            if let Some(bytes) = php_runtime::float::format_double_buf(
                f,
                i64::from(self.precision),
                false,
                &mut dbuf,
            ) {
                ser_ensure_cap(&mut self.buf, bytes.len() + 3)?;
                self.buf.push_bytes(b"d:");
                self.buf.push_bytes(bytes);
                self.buf.push(b';');
                return Some(());
            }
        }
        let s = zend_gcvt(f, self.precision, b'.', b'E');
        ser_ensure_cap(&mut self.buf, s.len() + 3)?;
        self.buf.push_bytes(b"d:");
        self.buf.push_bytes(s.as_bytes());
        self.buf.push(b';');
        Some(())
    }

    #[inline]
    fn put_class_header(&mut self, name: &[u8]) -> Option<()> {
        let mut tmp = [0u8; 32];
        let hdr = ser_fmt_unum(
            &mut tmp,
            b"O:",
            u64::try_from(name.len()).unwrap_or(u64::MAX),
            b":\"",
        );
        let total = hdr.len().checked_add(name.len())?.checked_add(2)?;
        ser_ensure_cap(&mut self.buf, total)?;
        self.buf.push_bytes(hdr);
        self.buf.push_bytes(name);
        self.buf.push_bytes(b"\":");
        Some(())
    }

    /// Writes a declared property's mangled key (`\0Class\0prop`, `\0*\0prop`,
    /// or `prop`) directly into `self.buf` without intermediate `ZStr` allocation.
    #[inline]
    fn put_prop_key(&mut self, pi: &crate::class::PropInfo) -> Option<()> {
        match pi.visibility() {
            crate::func::flags::PRIVATE => {
                let cls = pi.class.as_bytes();
                let name = pi.name.as_bytes();
                let len = 2usize.checked_add(cls.len())?.checked_add(name.len())?;
                let mut tmp = [0u8; 32];
                let hdr = ser_fmt_unum(
                    &mut tmp,
                    b"s:",
                    u64::try_from(len).unwrap_or(u64::MAX),
                    b":\"",
                );
                let total = hdr.len().checked_add(len)?.checked_add(2)?;
                ser_ensure_cap(&mut self.buf, total)?;
                self.buf.push_bytes(hdr);
                self.buf.push(0);
                self.buf.push_bytes(cls);
                self.buf.push(0);
                self.buf.push_bytes(name);
                self.buf.push_bytes(b"\";");
                Some(())
            }
            crate::func::flags::PROTECTED => {
                let name = pi.name.as_bytes();
                let len = 3usize.checked_add(name.len())?;
                let mut tmp = [0u8; 32];
                let hdr = ser_fmt_unum(
                    &mut tmp,
                    b"s:",
                    u64::try_from(len).unwrap_or(u64::MAX),
                    b":\"",
                );
                let total = hdr.len().checked_add(len)?.checked_add(2)?;
                ser_ensure_cap(&mut self.buf, total)?;
                self.buf.push_bytes(hdr);
                self.buf.push_bytes(b"\0*\0");
                self.buf.push_bytes(name);
                self.buf.push_bytes(b"\";");
                Some(())
            }
            _ => self.put_string(pi.name.as_bytes()),
        }
    }

    #[inline]
    fn value(&mut self, v: &Value) -> Option<()> {
        match v.kind() {
            Kind::Undef | Kind::Null => self.push_bytes(b"N;"),
            Kind::Bool(false) => self.push_bytes(b"b:0;"),
            Kind::Bool(true) => self.push_bytes(b"b:1;"),
            Kind::Int(i) => self.put_num(b"i:", *i, b";"),
            Kind::Float(f) => self.put_float(*f),
            Kind::Str(s) => self.put_string(s.as_bytes()),
            Kind::Array(a) => self.array(a),
            Kind::Object(o) => self.object(o),
            // References nobody else holds (`rc == 1`) serialize as plain values.
            Kind::Reference(r) if r.refcount() == 1 => {
                let inner = r.borrow();
                self.value(&inner)
            }
            _ => None,
        }
    }

    fn array(&mut self, a: &ZArray) -> Option<()> {
        if self.depth >= SERIALIZE_DEPTH || self.vm.native_stack_exhausted_cached() != Some(false) {
            return None;
        }
        if a.is_empty() {
            return self.push_bytes(b"a:0:{}");
        }
        // Only a counted array with `refcount() > 1` can participate in a cycle
        // (the enclosing frame holds one handle and any back-edge holds another).
        let track = !a.is_uncounted() && a.refcount() > 1;
        if track {
            let addr = a.addr();
            if self.active_arrays[..self.active_arrays_len].contains(&addr)
                || self.active_arrays_len >= SERIALIZE_MAX_ACTIVE_ARRAYS
            {
                return None;
            }
            self.active_arrays[self.active_arrays_len] = addr;
            self.active_arrays_len += 1;
        }
        self.depth += 1;
        self.put_len(b"a:", a.len(), b":{")?;
        // Each element writes at least 6 bytes (`i:0;N;`); reserve a bounded
        // hint up front to cut intermediate reallocations on medium arrays.
        let hint = a.len().saturating_mul(6).min(4096);
        ser_ensure_cap(&mut self.buf, hint)?;
        if a.is_packed() {
            let used = a.used() as usize;
            // SAFETY: `a` is non-empty and `a.is_packed()` is true, so
            // `packed_slots()` points to `used` initialised 16-byte `Value`
            // slots (holes are `Value::UNDEF`). No user code runs on this
            // direct path, so `a` cannot be mutated while `slice` is alive.
            let slice = unsafe { std::slice::from_raw_parts(a.packed_slots(), used) };
            if a.is_without_holes() {
                for (idx, elem) in slice.iter().enumerate() {
                    self.put_unum(b"i:", u64::try_from(idx).unwrap_or(u64::MAX), b";")?;
                    self.value(elem)?;
                }
            } else {
                for (idx, elem) in slice.iter().enumerate() {
                    if elem.is_undef() {
                        continue;
                    }
                    self.put_unum(b"i:", u64::try_from(idx).unwrap_or(u64::MAX), b";")?;
                    self.value(elem)?;
                }
            }
        } else {
            for (k, elem) in a {
                self.put_key(k)?;
                self.value(elem)?;
            }
        }
        self.push_byte(b'}')?;
        self.depth -= 1;
        if track {
            self.active_arrays_len -= 1;
        }
        Some(())
    }

    fn object(&mut self, o: &php_runtime::Obj) -> Option<()> {
        use crate::class::{cflags, InternalKind};
        use crate::object::{self, oflags};

        const SPECIAL_FLAGS: u32 = oflags::LAZY
            | oflags::STALE_PROPS
            | oflags::PROP_ORDER
            | oflags::ENUM_CASE
            | oflags::EXTRA
            | oflags::TAIL_STATE
            | oflags::INLINE_NATIVE;

        if self.depth >= SERIALIZE_DEPTH || self.vm.native_stack_exhausted_cached() != Some(false) {
            return None;
        }
        let d = object::data(o);
        let handle = d.handle.get();
        if handle == 0
            || self.seen_objs[..self.seen_objs_len].contains(&handle)
            || self.seen_objs_len >= SERIALIZE_MAX_OBJS
        {
            return None;
        }
        if d.flags.get() & SPECIAL_FLAGS != 0 {
            return None;
        }
        let cls = &d.class;
        if cls.flags & cflags::ENUM != 0
            || cls.internal != InternalKind::None
            || cls.hooks.is_some()
            || cls.magic.serialize.is_some()
            || cls.magic.sleep.is_some()
            || ser_not_serializable(cls)
            || crate::builtins::serial::is_incomplete(cls)
            || (!cls.interfaces.is_empty() && cls.instance_of_name(b"serializable"))
        {
            return None;
        }
        self.seen_objs[self.seen_objs_len] = handle;
        self.seen_objs_len += 1;
        self.depth += 1;

        if cls.props.is_empty() {
            // `stdClass` and plain dynamic-only classes: serialize straight
            // from `d.dynamic` with zero `props_for` / `ZArray` allocation.
            let dynp = d.dynamic.try_borrow().ok()?;
            self.put_class_header(cls.name.as_bytes())?;
            if let Some(t) = dynp.as_ref().filter(|t| !t.is_empty()) {
                self.put_len(b"", t.len(), b":{")?;
                for (k, val) in t {
                    self.put_key(k)?;
                    self.value(val)?;
                }
                self.push_byte(b'}')?;
            } else {
                self.push_bytes(b"0:{}")?;
            }
            self.depth -= 1;
            return Some(());
        }

        // Plain class with declared properties (+ optional dynamic properties).
        self.object_declared(d, cls)
    }

    fn object_declared(
        &mut self,
        d: &crate::object::ObjectData,
        cls: &crate::class::Class,
    ) -> Option<()> {
        let slots = d.slots.try_borrow().ok()?;
        let dynp = d.dynamic.try_borrow().ok()?;
        let mut declared_count = 0usize;
        for pi in &cls.props {
            if pi.hooks.is_some() || pi.is_virtual() || pi.flags & crate::func::flags::STATIC != 0 {
                return None;
            }
            if slots.get(pi.slot as usize).is_some_and(Value::is_def) {
                declared_count += 1;
            }
        }
        let dyn_count = dynp.as_deref().map_or(0, HashTable::len);
        let total_props = declared_count + dyn_count;
        self.put_class_header(cls.name.as_bytes())?;
        if total_props == 0 {
            self.push_bytes(b"0:{}")?;
            self.depth -= 1;
            return Some(());
        }
        self.put_len(b"", total_props, b":{")?;
        for pi in &cls.props {
            if let Some(val) = slots.get(pi.slot as usize).and_then(Value::as_opt) {
                self.put_prop_key(pi)?;
                self.value(val)?;
            }
        }
        if let Some(t) = dynp.as_ref() {
            for (k, val) in t {
                self.put_key(k)?;
                self.value(val)?;
            }
        }
        self.push_byte(b'}')?;
        self.depth -= 1;
        Some(())
    }
}

/// Top-level leaf float serializer without `ZStrBuilder` overhead for common
/// precisions (`p != 0 && p <= 17`).
#[inline]
fn ser_leaf_float(f: f64, p: i32) -> Option<Value> {
    if p != 0 && p <= 17 {
        let mut dbuf = php_runtime::float::DoubleBuf::new();
        if let Some(bytes) =
            php_runtime::float::format_double_buf(f, i64::from(p), false, &mut dbuf)
        {
            let total = bytes.len() + 3;
            if total > 7 && !php_memlimit::would_fit(total + 64) {
                return None;
            }
            let mut tmp = [0u8; 72];
            tmp[0] = b'd';
            tmp[1] = b':';
            tmp[2..2 + bytes.len()].copy_from_slice(bytes);
            tmp[2 + bytes.len()] = b';';
            return Some(Value::Str(ZStr::from(&tmp[..total])));
        }
    }
    let s = zend_gcvt(f, p, b'.', b'E');
    let total = s.len() + 3;
    if !php_memlimit::would_fit(total.saturating_add(64)) {
        return None;
    }
    let mut buf = php_runtime::string::ZStrBuilder::with_capacity(total);
    buf.push_bytes(b"d:");
    buf.push_bytes(s.as_bytes());
    buf.push(b';');
    Some(Value::Str(buf.finish()))
}

/// Top-level leaf string serializer directly into an inline or exact-sized `ZStr`.
#[inline]
fn ser_leaf_str(s: &[u8]) -> Option<Value> {
    let mut hdr_buf = [0u8; 32];
    let hdr = ser_fmt_unum(
        &mut hdr_buf,
        b"s:",
        u64::try_from(s.len()).unwrap_or(u64::MAX),
        b":\"",
    );
    let total = hdr.len().checked_add(s.len())?.checked_add(2)?;
    if total <= 32 {
        if total > 7 && !php_memlimit::would_fit(64) {
            return None;
        }
        let mut tmp = [0u8; 32];
        tmp[..hdr.len()].copy_from_slice(hdr);
        tmp[hdr.len()..hdr.len() + s.len()].copy_from_slice(s);
        tmp[hdr.len() + s.len()] = b'"';
        tmp[hdr.len() + s.len() + 1] = b';';
        return Some(Value::Str(ZStr::from(&tmp[..total])));
    }
    if !php_memlimit::would_fit(total.saturating_add(64)) {
        return None;
    }
    let mut buf = php_runtime::string::ZStrBuilder::with_capacity(total);
    buf.push_bytes(hdr);
    buf.push_bytes(s);
    buf.push_bytes(b"\";");
    Some(Value::Str(buf.finish()))
}

/// `serialize(mixed $value)` direct acyclic fast path into
/// [`php_runtime::string::ZStrBuilder`]
/// (ref: `ext/standard/var.c` `php_var_serialize_intern()`).
fn serialize(vm: &Vm, args: &[&Value]) -> Option<Value> {
    let [v] = args else {
        return None;
    };
    if crate::builtins::serial::is_active() {
        return None;
    }
    // Fast leaf paths without allocating a `ZStrBuilder` (short results such as
    // `N;`, `b:0;`, `i:42;`, `d:1.5;`, `s:0:"";` stay inline in-word `ZStr`s).
    let init_cap = match v.kind() {
        Kind::Undef | Kind::Null => return Some(Value::Str(ZStr::from("N;"))),
        Kind::Bool(false) => return Some(Value::Str(ZStr::from("b:0;"))),
        Kind::Bool(true) => return Some(Value::Str(ZStr::from("b:1;"))),
        Kind::Int(i) => {
            let mut tmp = [0u8; 32];
            let bytes = ser_fmt_num(&mut tmp, b"i:", *i, b";");
            if bytes.len() > 7 && !php_memlimit::would_fit(64) {
                return None;
            }
            return Some(Value::Str(ZStr::from(bytes)));
        }
        Kind::Float(f) => return ser_leaf_float(*f, precision_digits(vm.serialize_precision)),
        Kind::Str(s) => return ser_leaf_str(s.as_bytes()),
        Kind::Array(a) => {
            if vm.native_stack_exhausted_cached() != Some(false) {
                return None;
            }
            if a.is_empty() {
                return Some(Value::Str(ZStr::from("a:0:{}")));
            }
            a.len().saturating_mul(6).clamp(64, 4096)
        }
        Kind::Object(_) => {
            if vm.native_stack_exhausted_cached() != Some(false) {
                return None;
            }
            64
        }
        _ => return None,
    };
    if !php_memlimit::would_fit(init_cap.saturating_add(128)) {
        return None;
    }
    let mut ser = DirectSer {
        vm,
        buf: php_runtime::string::ZStrBuilder::with_capacity(init_cap),
        precision: precision_digits(vm.serialize_precision),
        depth: 0,
        seen_objs: [0; SERIALIZE_MAX_OBJS],
        seen_objs_len: 0,
        active_arrays: [0; SERIALIZE_MAX_ACTIVE_ARRAYS],
        active_arrays_len: 0,
    };
    ser.value(v)?;
    Some(Value::Str(ser.buf.finish()))
}

/// The longest URL `parse_url()` answers here.
const PARSE_URL_MAX: usize = 2048;

thread_local! {
    /// The keys of `parse_url()`'s array, in the order the components are
    /// added, permanently interned (outside request memory accounting) so all
    /// 8 keys — including 8-byte `"fragment"` — are uncounted (`STATIC_KEYS`)
    /// and pre-hashed once.
    static URL_KEYS: [ZStr; 8] = php_memlimit::persistent(|| {
        [
            "scheme", "host", "port", "user", "pass", "path", "query", "fragment",
        ]
        .map(ZStr::intern_permanent)
    });
}

/// The array `parse_url()` returns: pre-allocates a mixed `HashTable` of the
/// exact component count (avoiding `packed_to_hash()`), scans the URL once up
/// front with SSE2/SWAR `url::has_controlchars()` (skipping all 7
/// per-component control-char scans on clean URLs), and inserts permanent
/// `URL_KEYS` so `STATIC_KEYS` stays set.
///
/// # Observability invariants
/// - Preserves exact component key order (`scheme`, `host`, `port`, `user`,
///   `pass`, `path`, `query`, `fragment`) and control-char replacement
///   (`0x00..=0x1F | 0x7F -> '_'`).
/// - Initializing `URL_KEYS` runs under `php_memlimit::persistent` so
///   `memory_get_usage()` is unaffected.
fn url_array(u: &ZStr, p: &url::UrlSpans) -> Value {
    let count = usize::from(p.scheme.is_some())
        + usize::from(p.host.is_some())
        + usize::from(p.port.is_some())
        + usize::from(p.user.is_some())
        + usize::from(p.pass.is_some())
        + usize::from(p.path.is_some())
        + usize::from(p.query.is_some())
        + usize::from(p.fragment.is_some());
    let mut t = HashTable::with_capacity_mixed(count);
    let has_ctrl = url::has_controlchars(u.as_bytes());
    URL_KEYS.with(|keys| {
        let text = |r: &Option<Range<usize>>| r.clone().map(|r| url_text_checked(u, r, has_ctrl));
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

/// The component of `u` at `r`, replacing control characters only when
/// `has_ctrl` indicates the input contains at least one.
#[inline]
fn url_text_checked(u: &ZStr, r: Range<usize>, has_ctrl: bool) -> Value {
    let b = &u.as_bytes()[r];
    Value::Str(if has_ctrl && url::has_controlchars(b) {
        ZStr::from_slice_mapped(b, url::replace_controlchars_in)
    } else if b.len() == u.len() {
        u.clone()
    } else {
        ZStr::from(b)
    })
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
    let Some(t) = vm.find_class_named(target) else {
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
    date_state::with_default_tz_at(
        vm.ini.generation(),
        || vm.ini.get("date.timezone"),
        |tz| Value::Str(api::date_zstr(format.as_bytes(), ts, tz)),
    )
}

/// `gmdate(string $format, ?int $timestamp = null)`
/// (ref: `ext/date/php_date.c` `PHP_FUNCTION(gmdate)`).
fn gmdate(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    if args.len() > 2 {
        return None;
    }
    let format = date_format(args)?;
    let ts = date_ts(args, 1)?;
    Some(Value::Str(api::gmdate_zstr(format.as_bytes(), ts)))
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
    (b"strtotime", super::date::strtotime),
];
