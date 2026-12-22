// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Direct leaf builtins: `is_callable()`, `get_cfg_var()`, `getopt()`,
//! `http_get_last_response_headers()`, date timezone/errors, and intl
//! timezone factory functions.

use crate::ext::{
    filter_has_var_in_place, http_last_headers, intl_fn, intl_in_place,
    json_last_error_msg_in_place,
};
use crate::func::flags;
use crate::object;
use crate::vm::Vm;
use php_runtime::Kind;
use php_runtime::{Value, ZArray, ZStr};

use super::Entry;

/// `is_callable($value[, $syntax_only])` without `$callable_name` for
/// shapes that never autoload, deprecate, or throw.
fn is_callable(vm: &Vm, args: &[&Value]) -> Option<Value> {
    let (v, syntax_only) = match args {
        [v] => (*v, false),
        [v, so] => match so.kind() {
            Kind::Bool(b) => (*v, *b),
            _ => return None,
        },
        _ => return None,
    };
    match v.kind() {
        Kind::Undef
        | Kind::Null
        | Kind::Bool(_)
        | Kind::Int(_)
        | Kind::Float(_)
        | Kind::Resource(_) => Some(Value::Bool(false)),
        Kind::Str(s) => {
            if syntax_only {
                return Some(Value::Bool(true));
            }
            let b = s.as_bytes();
            if b.is_empty() || b[0] == b'\\' {
                return None;
            }
            if let Some(i) = b.windows(2).position(|w| w == b"::") {
                return static_callable(vm, &b[..i], &b[i + 2..]).map(Value::Bool);
            }
            if b.contains(&b':') {
                return None;
            }
            // A name without capitals (most are) is looked up as it is.
            if !b.iter().any(u8::is_ascii_uppercase) {
                return Some(Value::Bool(vm.functions.contains_key(b)));
            }
            Some(Value::Bool(crate::classlink::with_lc(b, |lc| {
                vm.functions.contains_key(lc)
            })))
        }
        Kind::Object(o) => {
            let cls = object::class_of(o);
            if crate::typecheck::is_closure_class(cls) {
                return Some(Value::Bool(true));
            }
            if syntax_only {
                return Some(Value::Bool(cls.magic.invoke.is_some()));
            }
            match &cls.magic.invoke {
                None => Some(Value::Bool(false)),
                Some(m) if m.flags & (flags::PRIVATE | flags::PROTECTED) == 0 => {
                    Some(Value::Bool(true))
                }
                Some(_) => None,
            }
        }
        Kind::Array(a) => {
            if a.len() != 2 {
                return Some(Value::Bool(false));
            }
            let (Some(v0), Some(v1)) = (a.get_int(0), a.get_int(1)) else {
                return Some(Value::Bool(false));
            };
            if v0.is_reference() || v1.is_reference() {
                return None;
            }
            let Kind::Str(mname) = v1.kind() else {
                return Some(Value::Bool(false));
            };
            if syntax_only {
                return Some(Value::Bool(matches!(
                    v0.kind(),
                    Kind::Object(_) | Kind::Str(_)
                )));
            }
            let o = match v0.kind() {
                Kind::Object(o) => o,
                Kind::Str(c) => {
                    return static_callable(vm, c.as_bytes(), mname.as_bytes()).map(Value::Bool)
                }
                _ => return None,
            };
            let mb = mname.as_bytes();
            if mb.contains(&b':') {
                return None;
            }
            let cls = object::class_of(o);
            if let Some(m) = cls.find_method(mb) {
                if m.flags & (flags::PRIVATE | flags::PROTECTED) == 0 {
                    return Some(Value::Bool(true));
                }
                return None;
            }
            // (A class's own `get_method` may know more: a closure's
            // `__invoke`, a PDO driver's methods.)
            if cls.magic.call.is_none()
                && cls.hooks.is_none()
                && !crate::typecheck::is_closure_class(cls)
            {
                Some(Value::Bool(false))
            } else {
                None
            }
        }
        Kind::Reference(_) => None,
    }
}

/// `is_callable(['Class', 'm'])` / `is_callable('Class::m')` of a public
/// static method of a class already loaded (no autoload to run), which is
/// callable from anywhere: `Some(true)`. Anything else (`self`, a missing
/// class or method, an instance or non-public method, an abstract one, a
/// trait's or interface's, `__callStatic`) is left to `zend_is_callable()`.
fn static_callable(vm: &Vm, class: &[u8], method: &[u8]) -> Option<bool> {
    use crate::class::cflags;
    if class.is_empty() || class[0] == b'\\' || method.is_empty() || method.contains(&b':') {
        return None;
    }
    let cls = vm.find_class(class)?;
    if cls.flags & (cflags::TRAIT | cflags::INTERFACE) != 0 {
        return None;
    }
    let m = cls.find_method(method)?;
    let mask = flags::STATIC | flags::ABSTRACT | flags::PRIVATE | flags::PROTECTED;
    (m.flags & mask == flags::STATIC).then_some(true)
}

/// `get_cfg_var(string $option)`.
fn get_cfg_var(vm: &Vm, args: &[&Value]) -> Option<Value> {
    let &[Kind::Str(name)] = php_runtime::Kinds::of(args).as_slice() else {
        return None;
    };
    Some(
        vm.configuration_value(name.as_bytes())
            .unwrap_or(Value::Bool(false)),
    )
}

/// `getopt(string $short_options)` when `$_SERVER['argv']` (or `$argv`) is
/// already materialised, holds only strings, and has no leading `-x` option
/// argument (`php_getopt()` returns EOF immediately at `optind = 1`).
fn getopt(vm: &Vm, args: &[&Value]) -> Option<Value> {
    let &[Kind::Str(_)] = php_runtime::Kinds::of(args).as_slice() else {
        return None;
    };
    // Only answer when `$_SERVER` is already materialised (otherwise the
    // framed handler triggers `is_auto_global("_SERVER")`).
    let server = vm.globals.symtab_get(b"_SERVER")?;
    let argv = match server.kind() {
        Kind::Array(s) => s.get_str(b"argv"),
        _ => None,
    }
    .or_else(|| vm.globals.symtab_get(b"argv"))?;
    let Some(arg_list) = argv.as_array() else {
        return None;
    };
    let mut iter = arg_list.values();
    let Some(first) = iter.next() else {
        return Some(Value::Array(ZArray::new()));
    };
    if !first.ty_in(php_runtime::tymask::STRING) {
        return None;
    }
    let Some(second) = iter.next() else {
        return Some(Value::Array(ZArray::new()));
    };
    let Some(s1) = second.as_str() else {
        return None;
    };
    let b1 = s1.as_bytes();
    // `php_getopt()` stops at EOF on arg[1] when `ch(1, 0) != '-'` or
    // `ch(1, 1) == 0` (empty, NUL-terminated, or bare "-").
    if b1.first().copied() == Some(b'-') && b1.get(1).copied().is_some_and(|c| c != 0) {
        return None;
    }
    if !iter.all(|v| v.ty_in(php_runtime::tymask::STRING)) {
        return None;
    }
    Some(Value::Array(ZArray::new()))
}

/// `intltz_get_gmt()`.
fn intltz_get_gmt(vm: &Vm, args: &[&Value]) -> Option<Value> {
    if !args.is_empty() {
        return None;
    }
    intl_in_place(vm, intl_fn::TZ_GET_GMT, args)
}

/// `intltz_get_unknown()`.
fn intltz_get_unknown(vm: &Vm, args: &[&Value]) -> Option<Value> {
    if !args.is_empty() {
        return None;
    }
    intl_in_place(vm, intl_fn::TZ_GET_UNKNOWN, args)
}

/// `intltz_get_tz_data_version()`.
fn intltz_get_tz_data_version(vm: &Vm, args: &[&Value]) -> Option<Value> {
    if !args.is_empty() {
        return None;
    }
    intl_in_place(vm, intl_fn::TZ_GET_DATA_VERSION, args)
}

/// `intltz_get_id_for_windows_id(string $timezoneId, ?string $region = null)`.
fn intltz_get_id_for_windows_id(vm: &Vm, args: &[&Value]) -> Option<Value> {
    if !matches!(args.len(), 1 | 2) {
        return None;
    }
    intl_in_place(vm, intl_fn::TZ_GET_ID_FOR_WINDOWS_ID, args)
}

/// `filter_has_var(int $input_type, string $var_name)` when storage is already materialized.
fn filter_has_var(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let &[Kind::Int(ty), Kind::Str(name)] = php_runtime::Kinds::of(args).as_slice() else {
        return None;
    };
    filter_has_var_in_place(*ty, name.as_bytes()).map(Value::Bool)
}

/// `iptcparse(string $iptc_block)`: returns `false` directly when no `0x1C`
/// IPTC tag marker appears in the input.
fn iptcparse(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let &[Kind::Str(s)] = php_runtime::Kinds::of(args).as_slice() else {
        return None;
    };
    if !s.as_bytes().contains(&0x1c) {
        return Some(Value::Bool(false));
    }
    None
}

/// `json_last_error_msg()`.
fn json_last_error_msg(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    if !args.is_empty() {
        return None;
    }
    json_last_error_msg_in_place()
}

/// `http_get_last_response_headers()`.
fn http_get_last_response_headers(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    if !args.is_empty() {
        return None;
    }
    http_last_headers()
}

/// Formats a simple `sprintf`/`vsprintf` format string into a 256-byte
/// stack buffer: literal text, `%%`, and `%s`, `%d`, `%x`, `%X`, `%o`, `%b`
/// and non-negative `%u` with an optional `-` or `0` flag and width
/// (ref: `ext/standard/formatted_print.c`).
fn format_plain<'a>(fmt: &ZStr, mut vals: impl Iterator<Item = &'a Value>) -> Option<Value> {
    let fb = fmt.as_bytes();
    if !fb.contains(&b'%') {
        return Some(Value::Str(fmt.clone()));
    }
    let mut buf = [0u8; 256];
    let mut pos = 0usize;
    let mut i = 0usize;
    let len = fb.len();
    while i < len {
        let b = fb[i];
        if b != b'%' {
            if pos >= buf.len() {
                return None;
            }
            buf[pos] = b;
            pos += 1;
            i += 1;
            continue;
        }
        i += 1;
        // `php_formatted_print`'s flags this path takes: `-` (left
        // alignment) or `0` (zero padding), then a width. Anything else
        // (both flags, `+`, a custom pad, a precision, an argument
        // number) is the handler's.
        let (mut left, mut zero) = (false, false);
        while let Some(&f @ (b'-' | b'0')) = fb.get(i) {
            if f == b'-' {
                left = true;
            } else {
                zero = true;
            }
            i += 1;
        }
        if left && zero {
            return None;
        }
        let mut width = 0usize;
        while let Some(&d @ b'0'..=b'9') = fb.get(i) {
            width = width * 10 + usize::from(d - b'0');
            if width > buf.len() {
                return None;
            }
            i += 1;
        }
        let spec = *fb.get(i)?;
        i += 1;
        let mut digits = [0u8; 64];
        let mut long = [0u8; php_runtime::string::LONG_MAX_LEN];
        // The text, and whether a zero padding goes after its sign.
        let (piece, signed): (&[u8], bool) = match spec {
            b'%' if width == 0 && !left && !zero => (b"%", false),
            b's' => match vals.next()?.kind() {
                Kind::Str(s) => (s.as_bytes(), false),
                Kind::Int(n) => (php_runtime::string::format_long(*n, &mut long), false),
                Kind::Null => (&[][..], false),
                _ => return None,
            },
            b'd' => {
                let Kind::Int(n) = vals.next()?.kind() else {
                    return None;
                };
                (php_runtime::string::format_long(*n, &mut long), *n < 0)
            }
            b'u' => {
                let Kind::Int(n) = vals.next()?.kind() else {
                    return None;
                };
                if *n < 0 {
                    return None;
                }
                (php_runtime::string::format_long(*n, &mut long), false)
            }
            b'x' | b'X' | b'o' | b'b' => {
                let Kind::Int(n) = vals.next()?.kind() else {
                    return None;
                };
                // `php_sprintf_append2n`: the bits of the unsigned value.
                let (shift, alpha) = match spec {
                    b'x' => (4, b"0123456789abcdef"),
                    b'X' => (4, b"0123456789ABCDEF"),
                    b'o' => (3, b"0123456789abcdef"),
                    _ => (1, b"0123456789abcdef"),
                };
                let mask = (1u64 << shift) - 1;
                #[allow(clippy::cast_sign_loss)]
                let mut u = *n as u64;
                let mut at = digits.len();
                loop {
                    at -= 1;
                    #[allow(clippy::cast_possible_truncation)]
                    {
                        digits[at] = alpha[(u & mask) as usize];
                    }
                    u >>= shift;
                    if u == 0 {
                        break;
                    }
                }
                (&digits[at..], false)
            }
            _ => return None,
        };
        let pad = width.saturating_sub(piece.len());
        if pos + pad + piece.len() > buf.len() {
            return None;
        }
        if left {
            buf[pos..pos + piece.len()].copy_from_slice(piece);
            pos += piece.len();
            buf[pos..pos + pad].fill(b' ');
            pos += pad;
        } else if zero && signed {
            // `-0007`: the sign, then the zeros.
            buf[pos] = b'-';
            buf[pos + 1..pos + 1 + pad].fill(b'0');
            buf[pos + 1 + pad..pos + pad + piece.len()].copy_from_slice(&piece[1..]);
            pos += pad + piece.len();
        } else {
            buf[pos..pos + pad].fill(if zero { b'0' } else { b' ' });
            pos += pad;
            buf[pos..pos + piece.len()].copy_from_slice(piece);
            pos += piece.len();
        }
    }
    Some(Value::Str(php_runtime::ZStr::from(&buf[..pos])))
}

/// `vsprintf(string $format, array $values)`.
fn vsprintf(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let &[Kind::Str(fmt), Kind::Array(vals)] = php_runtime::Kinds::of(args).as_slice() else {
        return None;
    };
    format_plain(fmt, vals.values())
}

/// Dynamic `sprintf(string $format, mixed ...$values)`.
fn sprintf(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let (first, rest) = args.split_first()?;
    let Kind::Str(fmt) = first.kind() else {
        return None;
    };
    format_plain(fmt, rest.iter().copied())
}

/// `get_object_vars(object $object)` for non-lazy, non-hooked objects whose
/// declared properties are all public and without custom property-order state
/// (covers `stdClass`, `WP_Post`, `WP_Term`, etc. without `Args` framing or
/// `PropTableBuilder`).
fn get_object_vars(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let &[Kind::Object(o)] = php_runtime::Kinds::of(args).as_slice() else {
        return None;
    };
    let d = object::data(o);
    if !d.not_lazy() || d.extra().is_some() {
        return None;
    }
    let cls = &d.class;
    if cls.hooks.is_some() {
        return None;
    }
    if !cls
        .props
        .iter()
        .all(|p| p.visibility() == flags::PUBLIC && p.hooks.is_none())
    {
        return None;
    }
    let dyn_guard = d.dynamic.try_borrow().ok()?;
    let dyn_ref = dyn_guard.as_ref().filter(|t| !t.is_empty());
    if cls.props.is_empty() {
        object::note_property_table(d);
        let Some(dyn_t) = dyn_ref else {
            return Some(Value::Array(ZArray::new()));
        };
        if dyn_t.iter().all(|(k, v)| {
            !v.ty_in(php_runtime::tymask::REFERENCE)
                && matches!(k.kind(), php_runtime::KeyRef::Str(s) if php_runtime::ArrayKey::surely_str(s.as_bytes()))
        }) {
            return Some(Value::Array(ZArray::from_table((**dyn_t).clone())));
        }
        return None;
    }
    if dyn_ref.is_some() {
        return None;
    }
    object::note_property_table(d);
    let slots = d.slots.try_borrow().ok()?;
    let mut out = php_runtime::HashTable::with_capacity_mixed(cls.props.len());
    for pi in &cls.props {
        let Some(slot) = slots.get(pi.slot as usize) else {
            continue;
        };
        let Some(v) = slot.as_opt() else {
            continue;
        };
        let val = match v.kind() {
            Kind::Reference(r) if r.refcount() == 1 => r.get(),
            _ => v.clone(),
        };
        out.add_new_str(pi.name.clone(), val);
    }
    Some(Value::Array(ZArray::from_table(out)))
}

pub(super) const ENTRIES: &[Entry] = &[
    (b"is_callable", is_callable),
    (b"get_cfg_var", get_cfg_var),
    (b"getopt", getopt),
    (b"date_timezone_get", super::date::date_timezone_get),
    (b"date_diff", super::date::date_diff),
    (b"timezone_name_get", super::date::timezone_name_get),
    (b"date_get_last_errors", super::date::date_get_last_errors),
    (b"intltz_get_gmt", intltz_get_gmt),
    (b"intltz_get_unknown", intltz_get_unknown),
    (b"intltz_get_tz_data_version", intltz_get_tz_data_version),
    (
        b"intltz_get_id_for_windows_id",
        intltz_get_id_for_windows_id,
    ),
    (b"filter_has_var", filter_has_var),
    (b"iptcparse", iptcparse),
    (b"json_last_error_msg", json_last_error_msg),
    (
        b"http_get_last_response_headers",
        http_get_last_response_headers,
    ),
    // (String functions past the strings group's size.)
    (b"addcslashes", super::strings::addcslashes),
    (b"convert_uuencode", super::strings::convert_uuencode),
    (b"unpack", super::text::unpack),
    (
        b"array_merge_recursive",
        super::arrays::array_merge_recursive,
    ),
    (b"vsprintf", vsprintf),
    (b"sprintf", sprintf),
    (b"get_object_vars", get_object_vars),
];
