// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Handlers of the opcodes that `zend_try_compile_special_func()` compiles
//! builtin calls to (ref: `Zend/zend_compile.c` `zend_compile_func_strlen`,
//! `_count`, `_typecheck`, `_gettype`, `_defined`, `_in_array`,
//! `_array_key_exists`; `Zend/zend_vm_def.h` `ZEND_STRLEN`, `ZEND_COUNT`,
//! `ZEND_TYPE_CHECK`, `ZEND_GET_TYPE`, `ZEND_DEFINED`, `ZEND_IN_ARRAY`,
//! `ZEND_ARRAY_KEY_EXISTS`; `Zend/zend_execute.c` `zend_quick_check_constant`,
//! `zend_array_key_exists_fast`, `zend_array_key_exists_error`).
//!
//! The opcodes run in the caller's frame: no builtin frame is pushed, so
//! a `TypeError` they raise has no `strlen()` line in its trace, exactly as
//! in php-src. The common operand types are handled inline by the run
//! loop; the rest comes here.
//!
//! Also here: frameless internal calls (ref: `Zend/zend_frameless_function.h`,
//! `ZEND_FRAMELESS_ICALL_n` in `Zend/zend_vm_def.h`), which call a handler
//! without pushing its call frame.

use crate::call::forget_unallocated;
use crate::compiler::SPECIAL_BUILTINS;
use crate::func::{flags, Args, Builtin, Func};
use crate::typecheck::given_type;
use crate::vm::{PendingCall, Vm, VmResult};
use php_runtime::{KeyRef, Kind, Owned};
use php_runtime::{Value, ZArray, ZStr};
use php_stdstr::transform::TrimMode;
use std::rc::Rc;

impl Vm {
    /// [`crate::compiler::CompileOptions::special_builtins`] for the
    /// current function table: the special builtins registered as
    /// (non-deprecated) internal functions. A disabled function redeclared
    /// in user code keeps its calls, and so does everything under
    /// [`Vm::compile_no_builtins`] (`ZEND_COMPILE_NO_BUILTINS`).
    pub(crate) fn special_builtins(&self) -> u32 {
        if self.compile_no_builtins {
            return 0;
        }
        let mut mask = 0;
        for (i, name) in SPECIAL_BUILTINS.iter().enumerate() {
            let internal = matches!(
                self.functions.get(name.as_bytes()),
                Some(Func::Builtin(b)) if b.flags & (flags::DEPRECATED | flags::NODISCARD) == 0
            );
            if internal {
                mask |= 1 << i;
            }
        }
        mask
    }

    /// `ZEND_COUNT` for an operand that is not an array. Objects run the
    /// `count()` builtin (`count_elements` handlers and `Countable`);
    /// anything else is a `TypeError`.
    #[cold]
    #[inline(never)]
    pub(crate) fn op_count_slow(&mut self, v: Value, sizeof: bool) -> VmResult<Value> {
        let name = if sizeof { "sizeof" } else { "count" };
        let v = match v.try_into_ref() {
            Ok(r) => r.get(),
            Err(other) => other,
        };
        match v.into_owned() {
            Owned::Array(a) => Ok(Value::Int(i64::try_from(a.len()).unwrap_or(i64::MAX))),
            v @ Owned::Object(_) => self.special_func_fallback(name, Value::from(v)),
            v => {
                let v = Value::from(v);
                Err(self.make_throw(
                    "TypeError",
                    &format!(
                        "{name}(): Argument #1 ($value) must be of type Countable|array, {} given",
                        given_type(&v)
                    ),
                ))
            }
        }
    }

    /// Runs special builtin `name` as a regular internal call with
    /// argument `v` (the operand kinds an opcode leaves to the builtin).
    /// Like the opcode, the call is hidden from observers.
    #[cold]
    #[inline(never)]
    fn special_func_fallback(&mut self, name: &str, v: Value) -> VmResult<Value> {
        let Some(Func::Builtin(b)) = self.functions.get(name.as_bytes()).cloned() else {
            std::hint::cold_path();
            return Err(self.make_throw("Error", &format!("Call to undefined function {name}()")));
        };
        let mut call = PendingCall::new(Func::Builtin(b.clone()));
        call.args.push(v);
        call.direct = true;
        // (The opcode's own call: a violation is reported in it.)
        call.vm_fcall = true;
        let strict = self.frame().code().strict_types;
        if php_runtime::hint::unexpected(self.observer.enabled) {
            self.observer.quiet_builtin = true;
        }
        self.call_builtin(&b, call, strict)
    }
}

/// The frameless-call classes, kept in bits 27..=31 of a builtin
/// function's flags ([`crate::func::flags::FRAMELESS`]): php-src's
/// frameless functions (`ZEND_FRAMELESS_FUNCTION` in ext/standard) plus
/// `abs()`, `chr()`, `ord()` and the math functions. Each class names the
/// argument shapes for which its handler has no diagnostic, exception,
/// callback, frame inspection or immediate memory-limit fatal (see
/// [`frameless_args`]); for those shapes no frame can be observed, so
/// whether php-src has a frameless variant does not matter.
mod fl {
    /// `abs(int|float)`.
    pub(super) const ABS: u32 = 1;
    /// `dechex(int)`.
    pub(super) const DECHEX: u32 = 2;
    /// `strtolower(string)`, `strtoupper(string)`.
    pub(super) const CASE: u32 = 3;
    /// `trim()`, `ltrim()`, `rtrim()` of a string, with a character list
    /// without a `..` range (`php_charmask()` warns about invalid ones).
    pub(super) const TRIM: u32 = 4;
    /// `dirname(string[, int])` with at least one level (else a
    /// `ValueError`).
    pub(super) const DIRNAME: u32 = 5;
    /// `is_numeric()` of a scalar.
    pub(super) const IS_NUMERIC: u32 = 6;
    /// `ord()` of a one-byte string (master deprecates other lengths).
    pub(super) const ORD: u32 = 7;
    /// `chr()` of 0..=255 (master deprecates other values).
    pub(super) const CHR: u32 = 8;
    /// `strpos(string, string[, int])` with an offset inside the haystack
    /// (else a `ValueError`).
    pub(super) const STRPOS: u32 = 9;
    /// `str_contains()`, `str_starts_with()`, `str_ends_with()`.
    pub(super) const STR_TEST: u32 = 10;
    /// `max()`, `min()` of two scalars.
    pub(super) const MIN_MAX: u32 = 11;
    /// `substr(string, int[, ?int])`.
    pub(super) const SUBSTR: u32 = 12;
    /// `strstr(string, string[, bool])`.
    pub(super) const STRSTR: u32 = 13;
    /// `in_array()` of a scalar in an array, strict, or loose over a short
    /// haystack without objects or resources (whose comparisons can warn
    /// or call `__toString()`).
    pub(super) const IN_ARRAY: u32 = 14;
    /// `str_replace(string, string, string)` (its direct leaf declines a
    /// growing result that would not fit the memory limit, which the handler
    /// reports as a fatal), and
    /// `str_replace(array, string, string)` of search strings none shorter
    /// than the replacement (another element is converted, which can warn).
    pub(super) const STR_REPLACE: u32 = 15;
    /// `strtr(string, string, string)`.
    pub(super) const STRTR: u32 = 16;
    /// The one-argument float functions (`sqrt()`, `sin()`, `exp()`, ...,
    /// `floor()`, `ceil()`, `is_nan()`) of an int or a float: zpp widens an
    /// int silently in both modes (`zend_parse_arg_double_slow`), and the
    /// handlers read it as a float either way.
    pub(super) const FLOAT: u32 = 17;
    /// The two-argument float functions (`atan2()`, `hypot()`, `fmod()`,
    /// `fdiv()`, `fpow()`) of ints or floats.
    pub(super) const FLOAT2: u32 = 18;
    /// `log()` of an int or a float without a base (a base can be invalid).
    pub(super) const LOG: u32 = 19;
    /// `round(int|float[, int])` without a mode (a mode can be invalid).
    pub(super) const ROUND: u32 = 20;
    /// `intdiv(int, int)` neither by zero nor of `PHP_INT_MIN` by -1.
    pub(super) const INTDIV: u32 = 21;
    /// `pi()`.
    pub(super) const PI: u32 = 22;
    /// The type tests (`is_int()`, `is_string()`, `is_null()`, ...) of any
    /// value: answered without a handler ([`crate::call::fast_eval`]).
    /// php-src calls them with frames; nothing they do can see one.
    pub(super) const TYPE_TEST: u32 = 23;
    /// `strlen()` of a string (another type is coerced or rejected).
    pub(super) const STRLEN: u32 = 24;
    /// `count()`, `sizeof()` of an array (a `Countable` object calls its
    /// `count()`).
    pub(super) const COUNT: u32 = 25;
    /// `array_key_exists()` (`key_exists()`) of a string or int key in an
    /// array (a float or `null` key can warn or deprecate, another type
    /// throws).
    pub(super) const KEY_EXISTS: u32 = 26;
    /// `get_class()`, `spl_object_id()` of an object (anything else is
    /// refused by the parameter's type): answered without a handler
    /// ([`crate::call::fast_eval`]), like the type tests.
    pub(super) const OBJECT_ARG: u32 = 27;
}

/// Runs `php-runtime`'s immutable-array `in_array()` / `array_search()`
/// side-index allocations and deallocations outside `memory_get_usage()` and
/// `memory_limit`.
fn in_array_persistent_scope(f: &mut dyn FnMut()) {
    php_memlimit::cached(f);
}

/// The frameless-call class bits ([`flags::FRAMELESS`]) of the builtin
/// function named `lc` (lower case), set when it is registered. Aliases
/// copy them with the other flags.
pub(crate) fn frameless_flags(lc: &[u8]) -> u32 {
    let class = match lc {
        b"abs" => fl::ABS,
        b"dechex" => fl::DECHEX,
        b"strtolower" | b"strtoupper" => fl::CASE,
        b"trim" | b"ltrim" | b"rtrim" => fl::TRIM,
        b"dirname" => fl::DIRNAME,
        b"is_numeric" => fl::IS_NUMERIC,
        b"ord" => fl::ORD,
        b"chr" => fl::CHR,
        b"strpos" => fl::STRPOS,
        b"str_contains" | b"str_starts_with" | b"str_ends_with" => fl::STR_TEST,
        b"max" | b"min" => fl::MIN_MAX,
        b"substr" => fl::SUBSTR,
        b"strstr" => fl::STRSTR,
        b"in_array" => {
            php_runtime::array::set_in_array_persistent_scope(Some(in_array_persistent_scope));
            fl::IN_ARRAY
        }
        b"str_replace" => fl::STR_REPLACE,
        b"strtr" => fl::STRTR,
        b"sqrt" | b"exp" | b"expm1" | b"log10" | b"log1p" | b"sin" | b"cos" | b"tan" | b"asin"
        | b"acos" | b"atan" | b"sinh" | b"cosh" | b"tanh" | b"asinh" | b"acosh" | b"atanh"
        | b"deg2rad" | b"rad2deg" | b"floor" | b"ceil" | b"is_nan" | b"is_finite"
        | b"is_infinite" => fl::FLOAT,
        b"atan2" | b"hypot" | b"fmod" | b"fdiv" | b"fpow" => fl::FLOAT2,
        b"log" => fl::LOG,
        b"round" => fl::ROUND,
        b"intdiv" => fl::INTDIV,
        b"pi" => fl::PI,
        b"is_int" | b"is_integer" | b"is_long" | b"is_string" | b"is_array" | b"is_bool"
        | b"is_null" | b"is_float" | b"is_double" | b"is_object" | b"is_resource"
        | b"is_scalar" | b"is_iterable" | b"is_countable" | b"gettype" => fl::TYPE_TEST,
        b"strlen" => {
            php_runtime::array::set_in_array_persistent_scope(Some(in_array_persistent_scope));
            fl::STRLEN
        }
        // (`array_is_list()`: of an array only, as `count()`.)
        b"count" | b"sizeof" | b"array_is_list" => fl::COUNT,
        b"get_class" | b"spl_object_id" => fl::OBJECT_ARG,
        b"array_key_exists" | b"key_exists" => fl::KEY_EXISTS,
        _ => return 0,
    };
    class << flags::FRAMELESS_SHIFT
}

/// The leaf classes ([`leaf_id`]): builtins outside php-src's frameless
/// list that two framework test suites call most through a frame they
/// have no use for (11.9M of 15.9M framed builtin calls).
pub(crate) mod leaf {
    pub(crate) const NONE: u16 = 0;
    /// `defined()` of a name without `::` (a class constant looks its
    /// class up, which may autoload).
    pub(crate) const DEFINED: u16 = 1;
    /// `microtime()`, `hrtime()`: no argument or a bool.
    pub(crate) const CLOCK: u16 = 2;
    /// `time()`.
    pub(crate) const NO_ARGS: u16 = 3;
    /// `explode()` with a separator that is not empty (its `ValueError`).
    pub(crate) const EXPLODE: u16 = 4;
    /// `implode(string, array)` of scalars and nulls (an array element
    /// warns, an object's `__toString()` runs).
    pub(crate) const IMPLODE: u16 = 5;
    /// `class_uses()`, `class_parents()`, `class_implements()` of an
    /// object or of the name of a loaded class (another name autoloads).
    pub(crate) const CLASS_INFO: u16 = 6;
    /// `method_exists()` of an object, or of the name of a loaded class.
    pub(crate) const METHOD_EXISTS: u16 = 7;
    /// `class_exists()`, `interface_exists()`, `trait_exists()`,
    /// `enum_exists()` of a loaded name, or without autoloading.
    pub(crate) const CLASS_EXISTS: u16 = 8;
    /// `assert(true)`.
    pub(crate) const ASSERT: u16 = 9;
    /// `mb_strlen()` in the default encoding (also given as null) or UTF-8
    /// (another name can be invalid).
    pub(crate) const MB_STRLEN: u16 = 10;
    /// `mb_substr()`, likewise.
    pub(crate) const MB_SUBSTR: u16 = 11;
    /// `mb_strpos()`, `mb_strrpos()` of two strings (an offset can be out
    /// of range).
    pub(crate) const MB_STRPOS: u16 = 12;
    /// `array_values()`, `array_key_first()`, `array_key_last()`,
    /// `array_first()`, `array_last()`, `array_keys()` of one array.
    pub(crate) const ARRAY1: u16 = 13;
    /// `array_reverse(array[, bool])`.
    pub(crate) const ARRAY_BOOL: u16 = 14;
    /// `array_merge()` of arrays.
    pub(crate) const ARRAYS: u16 = 15;
    /// `array_slice(array, int[, ?int[, bool]])`.
    pub(crate) const ARRAY_SLICE: u16 = 16;
    /// `strcspn()`, `strspn()`, `strcmp()`, `strcasecmp()` of two strings.
    pub(crate) const STR2: u16 = 17;
    /// `preg_quote(string[, ?string])`.
    pub(crate) const PREG_QUOTE: u16 = 18;
    /// `ucfirst()`, `lcfirst()`, `crc32()`, `function_exists()` of a
    /// string.
    pub(crate) const STR1: u16 = 19;
    /// `preg_match(string, string)` and `preg_match_all(string, string)` (no
    /// `$matches`: by reference) of a pattern the PCRE extension has
    /// compiled ([`crate::ext::preg_leaf`]); the three-argument calls of a
    /// plain `$matches` variable are `calls::preg_plain`'s.
    pub(crate) const PREG_MATCH: u16 = 20;
    /// `next()`, `prev()`, `reset()`, `end()` on a referenced array:
    /// advances the internal pointer in place and returns the current element
    /// (or `false`). Non-arrays fall back to the framed handler.
    pub(crate) const ARR_PTR: u16 = 21;
    /// `is_callable(object)`: a closure or an object with `__invoke()`
    /// (a string or an array names a function or method, which may
    /// autoload or deprecate).
    pub(crate) const IS_CALLABLE: u16 = 22;
    /// `array_pop()`, `array_shift()` of a sent reference to an array
    /// (their by-reference first parameter): the handler mutates the
    /// referenced array in place, as the framed call's does, and reports
    /// nothing (an empty array gives null).
    pub(crate) const ARR_POP: u16 = 23;
    /// `array_push()`, `array_unshift()` likewise, with values after the
    /// referenced array.
    pub(crate) const ARR_PUSH: u16 = 24;
    /// `array_splice(array_ref, int[, int|null])`: mutates the referenced
    /// array and returns the removed slice (a replacement array is the
    /// framed path's; kept out of this shape by the leaf argument gate).
    pub(crate) const ARR_SPLICE: u16 = 25;
    /// `sort()`, `rsort()`, `asort()`, `arsort()`, `ksort()`, `krsort()`,
    /// `shuffle()` of a referenced array: sorts in place, reports nothing
    /// (a non-array is the handler's `TypeError`, as on the framed path).
    pub(crate) const SORT_REF: u16 = 26;
    /// `date_timezone_get()` of a `DateTime`/`DateTimeImmutable` (any
    /// other object is the handler's `TypeError`, kept out by the argument
    /// gate); `date_timestamp_get()` and `date_offset_get()` are direct
    /// functions (`direct::date`).
    pub(crate) const DATE_OBJ1: u16 = 27;
    /// `timezone_name_get()` of a `DateTimeZone`.
    pub(crate) const DATE_TZ1: u16 = 28;
    /// `timezone_offset_get(DateTimeZone, DateTimeInterface)`.
    pub(crate) const DATE_TZ2: u16 = 29;
    /// `date_diff(DateTimeInterface, DateTimeInterface)`: a third
    /// (`$absolute`) argument is allowed; objects of another class are
    /// kept out by the argument gate.
    pub(crate) const DATE_DIFF: u16 = 30;
    /// `http_build_query()` of a flat array of scalars and nulls (an
    /// object value is the handler's deprecation).
    pub(crate) const HTTP_QUERY: u16 = 31;
}

/// The [`leaf`] class of the builtin function named `lc` (lower case).
pub(crate) fn leaf_id(lc: &[u8]) -> u16 {
    // The direct functions come first: a name in both is answered there.
    if let Some(class) = crate::direct::class_of(lc) {
        return class;
    }
    match lc {
        b"defined" => leaf::DEFINED,
        b"microtime" | b"hrtime" => leaf::CLOCK,
        b"time"
        | b"get_current_user"
        | b"pi"
        | b"date_default_timezone_get"
        | b"date_get_last_errors"
        | b"preg_last_error"
        | b"json_last_error"
        | b"http_get_last_response_headers"
        | b"unixtojd"
        | b"easter_days"
        | b"gettimeofday"
        | b"intltz_get_gmt"
        | b"intltz_get_unknown"
        | b"intltz_get_tz_data_version" => leaf::NO_ARGS,
        b"explode" => leaf::EXPLODE,
        b"implode" | b"join" => leaf::IMPLODE,
        b"class_uses" | b"class_parents" | b"class_implements" => leaf::CLASS_INFO,
        b"method_exists" => leaf::METHOD_EXISTS,
        b"class_exists" | b"interface_exists" | b"trait_exists" | b"enum_exists" => {
            leaf::CLASS_EXISTS
        }
        b"assert" => leaf::ASSERT,
        b"mb_strlen" => leaf::MB_STRLEN,
        b"mb_substr" => leaf::MB_SUBSTR,
        b"mb_strpos" | b"mb_strrpos" => leaf::MB_STRPOS,
        b"array_values" | b"array_key_first" | b"array_key_last" | b"array_first"
        | b"array_last" | b"array_keys" => leaf::ARRAY1,
        b"array_reverse" => leaf::ARRAY_BOOL,
        b"array_merge" => leaf::ARRAYS,
        b"array_slice" => leaf::ARRAY_SLICE,
        b"array_pop" | b"array_shift" => leaf::ARR_POP,
        b"array_push" | b"array_unshift" => leaf::ARR_PUSH,
        b"next" | b"prev" | b"reset" | b"end" => leaf::ARR_PTR,
        b"array_splice" => leaf::ARR_SPLICE,
        b"sort" | b"rsort" | b"asort" | b"arsort" | b"ksort" | b"krsort" | b"natsort"
        | b"natcasesort" | b"shuffle" | b"array_multisort" => leaf::SORT_REF,
        b"date_timezone_get" => leaf::DATE_OBJ1,
        b"timezone_name_get" => leaf::DATE_TZ1,
        b"timezone_offset_get" => leaf::DATE_TZ2,
        b"date_diff" => leaf::DATE_DIFF,
        b"http_build_query" => leaf::HTTP_QUERY,
        b"strcspn" | b"strspn" | b"strcmp" | b"strcasecmp" | b"strrpos" | b"stripos"
        | b"strripos" => leaf::STR2,
        b"preg_quote" => leaf::PREG_QUOTE,
        b"ucfirst" | b"lcfirst" | b"crc32" | b"function_exists" | b"chop" | b"rtrim" | b"ltrim"
        | b"trim" | b"nl2br" | b"md5" | b"sha1" | b"get_cfg_var" => leaf::STR1,
        b"preg_match" | b"preg_match_all" => leaf::PREG_MATCH,
        b"is_callable" => leaf::IS_CALLABLE,
        _ => leaf::NONE,
    }
}

impl Vm {}

/// Whether `call` of builtin `b` runs frameless. php-src's frameless
/// internal calls (`ZEND_FRAMELESS_ICALL_n`) skip the call frame and
/// synthesise one from the opline when the function reports an error
/// (`zend_fetch_debug_backtrace`, `zend_active_function_ex`). Here the
/// choice is made per call instead: a plain call ([`plain_call`]) of a
/// function with a frameless class runs without a frame only for
/// arguments with which nothing can see the frame ([`frameless_args`]:
/// accepted types, so zpp coerces nothing, and values the handler cannot
/// report about). Every other call, including each one that could warn or
/// throw, pushes the real builtin frame, which is the frame php-src would
/// synthesise: traces still show `#0 file(line): strpos(...)`.
#[inline]
pub(crate) fn frameless_call(b: &Builtin, call: &PendingCall) -> bool {
    let class = (b.flags & flags::FRAMELESS) >> flags::FRAMELESS_SHIFT;
    class != 0
        && b.flags & (flags::DEPRECATED | flags::NODISCARD) == 0
        && plain_call(call)
        && frameless_args(class, &call.args)
}

/// A call by name with positional arguments only and nothing bound to it:
/// what `ZEND_INIT_FCALL` and the `SEND` ops make of `f($a, $b)`.
/// Always inline: a few field tests, made out of line (~30 instructions
/// a frameless call) when merely `#[inline]`.
#[inline(always)]
#[allow(clippy::inline_always)]
fn plain_call(call: &PendingCall) -> bool {
    !call.has_named
        && !call.dynamic
        && !call.is_ctor
        && !call.has_extra()
        && call.this.is_none()
        && call.scope.is_none()
        && call.called.is_none()
        && call.closure.is_none()
}

/// Whether the handler of frameless class `class` ([`fl`]) runs for
/// `args` (as sent: by value, all passed) without anything that could
/// observe its frame: the values already have the declared types (no
/// coercion, deprecation or `TypeError`), and none of the class's error
/// conditions holds.
pub(crate) fn frameless_args(class: u32, args: &[Value]) -> bool {
    let mut refs: [Option<&Value>; 3] = [None; 3];
    let Some(sent) = refs.get_mut(..args.len()) else {
        return false;
    };
    for (r, a) in sent.iter_mut().zip(args) {
        *r = a.as_opt();
    }
    frameless_refs(class, sent)
}

/// [`frameless_args`] of borrowed arguments (`None`: a position not
/// sent, which no class takes).
fn frameless_refs(class: u32, args: &[Option<&Value>]) -> bool {
    use php_runtime::Kind::{Array, Bool, Float, Int, Null, Str};
    match (class, php_runtime::Kinds::of(args).as_slice()) {
        (fl::ABS | fl::FLOAT | fl::LOG | fl::ROUND, &[Some(Int(_) | Float(_))])
        | (fl::FLOAT2, &[Some(Int(_) | Float(_)), Some(Int(_) | Float(_))])
        | (fl::ROUND, &[Some(Int(_) | Float(_)), Some(Int(_))])
        | (fl::PI, &[])
        | (fl::DECHEX, &[Some(Int(_))])
        | (fl::CASE | fl::TRIM | fl::DIRNAME | fl::STRLEN, &[Some(Str(_))])
        | (fl::STRPOS | fl::STR_TEST | fl::STRSTR, &[Some(Str(_)), Some(Str(_))])
        | (fl::STRSTR, &[Some(Str(_)), Some(Str(_)), Some(Bool(_))])
        | (
            fl::SUBSTR,
            &[Some(Str(_)), Some(Int(_))] | &[Some(Str(_)), Some(Int(_)), Some(Int(_) | Null)],
        )
        | (fl::STRTR | fl::STR_REPLACE, &[Some(Str(_)), Some(Str(_)), Some(Str(_))])
        | (fl::TYPE_TEST, &[Some(_)])
        | (fl::OBJECT_ARG, &[Some(Kind::Object(_))])
        | (fl::COUNT, &[Some(Array(_))])
        | (fl::KEY_EXISTS, &[Some(Str(_) | Int(_)), Some(Array(_))]) => true,
        (fl::TRIM, &[Some(Str(_)), Some(Str(chars))]) => !has_char_range(chars.as_bytes()),
        (fl::DIRNAME, &[Some(Str(_)), Some(Int(levels))]) => *levels >= 1,
        (fl::IS_NUMERIC, &[Some(v)]) => is_scalar(v),
        (fl::ORD, &[Some(Str(s))]) => s.len() == 1,
        (fl::CHR, &[Some(Int(c))]) => (0..=255).contains(c),
        (fl::STRPOS, &[Some(Str(haystack)), Some(Str(_)), Some(Int(offset))]) => {
            offset_within(haystack.len(), *offset)
        }
        (fl::MIN_MAX, &[Some(a), Some(b)]) => is_scalar(a) && is_scalar(b),
        (fl::IN_ARRAY, &[Some(needle), Some(Array(haystack))]) => {
            is_scalar(needle) && loose_comparisons_silent(haystack)
        }
        (fl::IN_ARRAY, &[Some(needle), Some(Array(haystack)), Some(Bool(strict))]) => {
            is_scalar(needle) && (*strict || loose_comparisons_silent(haystack))
        }
        (fl::INTDIV, &[Some(Int(dividend)), Some(Int(divisor))]) => {
            *divisor != 0 && !(*dividend == i64::MIN && *divisor == -1)
        }
        (fl::STRTR, &[Some(Str(_)), Some(Array(pairs))]) => scalar_replacements(pairs),
        (fl::STR_REPLACE, &[Some(Array(search)), Some(Str(replace)), Some(Str(_))]) => {
            no_longer_searches(search, replace.len())
        }
        _ => false,
    }
}

/// Whether `str_replace(array, string, string)` with the search strings
/// `search` and a replacement of `replace_len` bytes reports nothing: every
/// element is a string (another is converted, which can warn) and none is
/// shorter than the replacement (the result cannot grow, so no memory is
/// reserved first).
fn no_longer_searches(search: &php_runtime::ZArray, replace_len: usize) -> bool {
    search
        .values()
        .all(|v| matches!(v.kind(), Kind::Str(s) if s.len() >= replace_len))
}

/// Whether `strtr(string, array)` of `pairs` reports nothing: no key is
/// the empty string ("Ignoring replacement of empty string") and every
/// replacement is a scalar or null, converted to a string silently (an
/// array or an object warns or throws).
fn scalar_replacements(pairs: &php_runtime::ZArray) -> bool {
    pairs.iter().all(|(k, v)| {
        !matches!(k.kind(), KeyRef::Str(s) if s.is_empty())
            && v.ty_in(
                php_runtime::tymask::UNDEF
                    | php_runtime::tymask::NULL
                    | php_runtime::tymask::BOOL
                    | php_runtime::tymask::LONG
                    | php_runtime::tymask::DOUBLE
                    | php_runtime::tymask::STRING,
            )
    })
}

/// Whether `v` is null or a scalar: a value whose comparisons and
/// conversions run no PHP code and report nothing.
#[inline]
fn is_scalar<'a>(v: impl AsKind<'a>) -> bool {
    matches!(
        v.as_kind(),
        Kind::Undef | Kind::Null | Kind::Bool(_) | Kind::Int(_) | Kind::Float(_) | Kind::Str(_)
    )
}

/// A value or its view, for the type tests that read only the type.
pub(crate) trait AsKind<'a> {
    fn as_kind(self) -> Kind<'a>;
}

impl<'a> AsKind<'a> for &'a Value {
    #[inline(always)]
    fn as_kind(self) -> Kind<'a> {
        self.kind()
    }
}

impl<'a> AsKind<'a> for Kind<'a> {
    #[inline(always)]
    fn as_kind(self) -> Kind<'a> {
        self
    }
}

/// Whether `php_charmask()` reads a `..` range in the character list
/// `chars` (and may warn that it is invalid).
pub(crate) fn has_char_range(chars: &[u8]) -> bool {
    chars.windows(2).any(|w| w == b"..")
}

/// Whether `offset` is inside a haystack of `len` bytes as `strpos()`
/// requires (`-len <= offset <= len`).
fn offset_within(len: usize, offset: i64) -> bool {
    let len = i64::try_from(len).unwrap_or(i64::MAX);
    (-len..=len).contains(&offset)
}

/// The longest haystack a loose frameless `in_array()` checks up front;
/// longer ones take the framed call rather than being walked twice.
const LOOSE_SCAN_MAX: usize = 32;

/// Whether the loose comparisons (`==`) of a scalar with each element of
/// `haystack` are silent: no element is an object (conversion warnings,
/// `__toString()`) or a resource, also behind a reference.
fn loose_comparisons_silent(haystack: &ZArray) -> bool {
    let silent = |v: &Value| !v.ty_in(php_runtime::tymask::OBJECT | php_runtime::tymask::RESOURCE);
    haystack.len() <= LOOSE_SCAN_MAX
        && haystack.values().all(|v| match v.kind() {
            Kind::Reference(r) => r.try_borrow().is_some_and(|inner| silent(&inner)),
            _ => silent(v),
        })
}

impl Vm {
    /// A [`frameless_call`]: the handler runs on the caller's frame with
    /// the arguments moved out of the pending call (and the declared
    /// defaults of omitted trailing parameters, as for a framed call).
    /// The call is a [`plain_call`], so only the function handle (moved
    /// into the handler's arguments) and the argument buffer (back to the
    /// pool) are left to release.
    pub(crate) fn call_builtin_frameless(
        &mut self,
        b: &Rc<Builtin>,
        call: PendingCall,
    ) -> VmResult<Value> {
        if self.magic_call_name.is_some() {
            self.magic_call_name = None;
        }
        let vm_fcall = call.vm_fcall;
        // (The rest of the call, a `plain_call` with no cold part to speak
        // of, goes with `call`.)
        let PendingCall {
            func,
            args: mut sent,
            ..
        } = call;
        let handle = match func {
            Func::Builtin(handle) => handle,
            Func::User(_) => b.clone(),
        };
        let nparams = b.params.len();
        let mut values = self.call_bufs.pooled_values();
        values.reserve(nparams);
        let mut passed = self.call_bufs.pooled_passed();
        passed.reserve(nparams);
        for arg in &mut sent {
            values.push(arg.take().unwrap_or_default());
            passed.push(true);
        }
        while values.len() < nparams {
            let i = values.len();
            match self.builtin_default(b, i) {
                Some(d) if i >= b.required as usize => {
                    values.push(d);
                    passed.push(false);
                }
                _ => break,
            }
        }
        let mut args = Args {
            values: values.into(),
            passed: passed.into(),
            named: Vec::new(),
            this: None,
            called: None,
            func: Some(handle),
        };
        let mut r = (b.handler)(self, &mut args);
        // `ZEND_VM_FCALL_INTERRUPT_CHECK`, after the call.
        if php_memlimit::is_pending() {
            r = self.oom_after_builtin(r, vm_fcall);
        }
        if r.is_ok() {
            if let Err(e) = self.check_interrupt() {
                r = Err(e);
            }
        }
        let values = args.values.take_owned();
        let passed = args.passed.take_owned();
        let named = std::mem::take(&mut args.named);
        forget_unallocated(named);
        self.put_val_vec(values);
        self.put_bool_vec(passed);
        self.put_arg_vec(sent.into_vec());
        r
    }
}

/// `dechex()` of `num` as its handler builds it
/// (`_php_math_longtobase(num, 16)`: the number read as unsigned, in
/// lower-case digits), without the handler's argument and result vectors.
#[inline(never)] // inside `quick_eval`, every `sqrt()` and `abs()` saved its registers
pub(crate) fn dechex_str(num: i64) -> ZStr {
    let mut value = u64::from_ne_bytes(num.to_ne_bytes());
    // A digit for every four bits up to the highest one set, one for 0
    // (`_php_math_longtobase_pwr2`'s length from `zend_ulong_nlz`).
    let digits = (67 - (value | 1).leading_zeros()) / 4;
    // The digits are asked for from the last (the lowest) to the first.
    ZStr::from_fn(digits as usize, |_| {
        let digit = b"0123456789abcdef"[usize::from((value & 15) as u8)];
        value >>= 4;
        digit
    })
}

/// [`quick_id`] of `abs()`: the ids of the math functions
/// ([`crate::call::ff`]) are below these.
pub(crate) const QUICK_ABS: u8 = 0x40;
/// [`quick_id`] of `ord()`.
pub(crate) const QUICK_ORD: u8 = 0x41;
/// [`quick_id`] of `chr()`.
pub(crate) const QUICK_CHR: u8 = 0x42;
/// [`quick_id`] of `dechex()`.
pub(crate) const QUICK_DECHEX: u8 = 0x43;
/// [`quick_id`] of `trim()` of one string (the default character list).
pub(crate) const QUICK_TRIM: u8 = 0x44;
/// [`quick_id`] of `ltrim()` of one string.
pub(crate) const QUICK_LTRIM: u8 = 0x45;
/// [`quick_id`] of `rtrim()` of one string.
pub(crate) const QUICK_RTRIM: u8 = 0x46;
/// [`quick_id`] of `strtolower()`.
pub(crate) const QUICK_LOWER: u8 = 0x47;
/// [`quick_id`] of `strtoupper()`.
pub(crate) const QUICK_UPPER: u8 = 0x48;
/// The first [`quick_id`] of the type tests, `strlen()` and `count()`:
/// this plus their [`crate::call::fe`] id, answered by
/// [`crate::call::fast_eval`] as [`frameless_inline`] answers them.
pub(crate) const QUICK_FAST: u8 = 0x60;
const _: () = assert!(crate::call::ff::COUNT <= QUICK_ABS);
#[cfg(test)]
const _: () = assert!(QUICK_UPPER < QUICK_STRPOS);
#[cfg(test)]
const _: () = assert!(QUICK_HYPOT < QUICK_FAST);
const _: () = assert!(QUICK_FAST + crate::call::fe::LAST < 0x7f);

/// The id of the builtin named `lc` (lower case) when its one-argument
/// call needs no handler ([`frameless_inline`]), with its frameless class:
/// what a tape instruction carries in place of the name (`exec/tape/strs.rs`).
/// `None` for every other function.
pub(crate) fn quick_id(lc: &[u8]) -> Option<(u8, u32)> {
    let class = frameless_flags(lc) >> flags::FRAMELESS_SHIFT;
    let id = match class {
        fl::ABS => QUICK_ABS,
        fl::ORD => QUICK_ORD,
        fl::CHR => QUICK_CHR,
        fl::DECHEX => QUICK_DECHEX,
        fl::FLOAT | fl::LOG | fl::ROUND => crate::call::float_fn_id(lc)?,
        fl::TRIM => match lc {
            b"trim" => QUICK_TRIM,
            b"ltrim" => QUICK_LTRIM,
            b"rtrim" => QUICK_RTRIM,
            _ => {
                std::hint::cold_path();
                return None;
            }
        },
        fl::CASE => match lc {
            b"strtolower" => QUICK_LOWER,
            b"strtoupper" => QUICK_UPPER,
            _ => {
                std::hint::cold_path();
                return None;
            }
        },
        _ => {
            std::hint::cold_path();
            return None;
        }
    };
    Some((id, class))
}

/// The tape's [`quick_id_n`] of `is_null()`, `is_array()`, ...,
/// `strlen()` and `count()` (namespaced calls of these are frameless
/// calls; a global one compiles to its own op): [`QUICK_FAST`] plus the
/// [`crate::call::fe`] id. Not [`quick_id`]'s, which the optimizer also
/// evaluates constant calls with (php-src's sccp does not fold these).
#[cfg(test)]
fn quick_fast_id(lc: &[u8]) -> Option<(u8, u32)> {
    let class = frameless_flags(lc) >> flags::FRAMELESS_SHIFT;
    if !matches!(
        class,
        fl::TYPE_TEST | fl::OBJECT_ARG | fl::STRLEN | fl::COUNT | fl::IS_NUMERIC
    ) {
        return None;
    }
    match crate::call::fast_eval_id(lc) {
        crate::call::fe::NONE => None,
        f => Some((QUICK_FAST + f, class)),
    }
}

/// [`frameless_inline`] of the function with id `id` ([`quick_id`]) for
/// the argument `v`, shape test included ([`frameless_args`] of one
/// argument for the id's class): the result, or `None` when the call
/// needs its handler (another type, `abs(PHP_INT_MIN)`, an `ord()` of a
/// string that is not one byte, a `chr()` outside 0..=255).
#[inline]
pub(crate) fn quick_eval(id: u8, v: &Value) -> Option<Value> {
    // By the function first, then the argument's type by its type byte
    // (`Z_PARAM_LONG`, `Z_PARAM_STR`): no view of the argument.
    match id {
        QUICK_ABS => {
            if let Some(i) = v.as_int() {
                (i != i64::MIN).then(|| Value::Int(i.abs()))
            } else {
                v.as_float().map(|x| Value::Float(x.abs()))
            }
        }
        QUICK_ORD => {
            let s = v.as_str()?;
            if s.len() == 1 {
                s.as_bytes().first().map(|&c| Value::Int(i64::from(c)))
            } else {
                None
            }
        }
        QUICK_CHR => u8::try_from(v.as_int()?)
            .ok()
            .map(|c| Value::Str(ZStr::from_byte(c))),
        QUICK_DECHEX => Some(Value::Str(dechex_str(v.as_int()?))),
        QUICK_TRIM => Some(Value::Str(trim_default(v.as_str()?, TrimMode::Both))),
        QUICK_LTRIM => Some(Value::Str(trim_default(v.as_str()?, TrimMode::Left))),
        QUICK_RTRIM => Some(Value::Str(trim_default(v.as_str()?, TrimMode::Right))),
        QUICK_LOWER => Some(Value::Str(case_quick(v.as_str()?, false))),
        QUICK_UPPER => Some(Value::Str(case_quick(v.as_str()?, true))),
        // (A reference is the handler's: the tests answer of its value.)
        id if (QUICK_FAST..=QUICK_FAST + crate::call::fe::LAST).contains(&id) => {
            if v.is_reference() {
                std::hint::cold_path();
                return None;
            }
            crate::call::fast_eval(id - QUICK_FAST, v)
        }
        id => crate::call::float_fn_eval(id, v),
    }
}

/// `strtoupper()` (`upper`) or `strtolower()` of `s`, as the handlers
/// return it (`zend_string_toupper` / `zend_string_tolower`: the string
/// itself when no byte changes). Out of line, as [`trim_default`].
#[inline(never)]
pub(crate) fn case_quick(s: &ZStr, upper: bool) -> ZStr {
    if upper {
        s.to_ascii_uppercase()
    } else {
        s.to_ascii_lowercase()
    }
}

/// `trim()`, `ltrim()` or `rtrim()` of `s` with the default character
/// list, as the handler (`php_trim_int()`) returns it: the string itself
/// when nothing is trimmed, the shared empty string when everything is,
/// else a copy of what is left. Out of line: the other quick functions'
/// paths keep their registers.
#[inline(never)]
pub(crate) fn trim_default(s: &ZStr, mode: TrimMode) -> ZStr {
    // The default list reports nothing (no `..` range to check).
    let mut notices = php_stdstr::error::Notices::new();
    let r = php_stdstr::transform::trim(s.as_bytes(), None, mode, &mut notices);
    if r.len() == s.len() {
        s.clone()
    } else if r.is_empty() {
        ZStr::empty()
    } else {
        ZStr::from(r)
    }
}

/// `trim()`, `ltrim()` or `rtrim()` of `s` with the character list
/// `chars`, which holds no `..` range (the handler then reports nothing),
/// as the handler returns it: see [`trim_default`].
#[cfg(test)]
#[inline(never)]
pub(crate) fn trim_chars(s: &ZStr, chars: &ZStr, mode: TrimMode) -> ZStr {
    let mut notices = php_stdstr::error::Notices::new();
    let r = php_stdstr::transform::trim(s.as_bytes(), Some(chars.as_bytes()), mode, &mut notices);
    if r.len() == s.len() {
        s.clone()
    } else if r.is_empty() {
        ZStr::empty()
    } else {
        ZStr::from(r)
    }
}

/// [`quick_id_n`] of `strpos()` with two or three arguments.
#[cfg(test)]
pub(crate) const QUICK_STRPOS: u8 = 0x50;
/// [`quick_id_n`] of `substr()` with two or three arguments.
#[cfg(test)]
pub(crate) const QUICK_SUBSTR: u8 = 0x51;
/// [`quick_id_n`] of `max()` with two arguments.
#[cfg(test)]
pub(crate) const QUICK_MAX: u8 = 0x52;
/// [`quick_id_n`] of `min()` with two arguments.
#[cfg(test)]
pub(crate) const QUICK_MIN: u8 = 0x53;
/// [`quick_id_n`] of `in_array()` with three arguments.
#[cfg(test)]
pub(crate) const QUICK_IN_ARRAY: u8 = 0x54;
/// [`quick_id_n`] of `str_contains()`.
#[cfg(test)]
pub(crate) const QUICK_STR_CONTAINS: u8 = 0x55;
/// [`quick_id_n`] of `str_starts_with()`.
#[cfg(test)]
pub(crate) const QUICK_STR_STARTS: u8 = 0x56;
/// [`quick_id_n`] of `str_ends_with()`.
#[cfg(test)]
pub(crate) const QUICK_STR_ENDS: u8 = 0x57;
/// [`quick_id_n`] of `array_key_exists()`.
#[cfg(test)]
pub(crate) const QUICK_KEY_EXISTS: u8 = 0x58;
/// `intdiv()` of two ints (not by zero, not `PHP_INT_MIN / -1`).
#[cfg(test)]
pub(crate) const QUICK_INTDIV: u8 = 0x59;
/// `fdiv()`, `fmod()`, `fpow()`, `hypot()` of ints and floats.
#[cfg(test)]
pub(crate) const QUICK_FDIV: u8 = 0x5a;
#[cfg(test)]
pub(crate) const QUICK_FMOD: u8 = 0x5b;
#[cfg(test)]
pub(crate) const QUICK_FPOW: u8 = 0x5c;
#[cfg(test)]
pub(crate) const QUICK_HYPOT: u8 = 0x5d;

/// The id of the builtin named `lc` (lower case) when its call with `argc`
/// arguments can be answered without its handler ([`quick_eval_n`]), with
/// its frameless class: what a tape instruction carries in place of the
/// name (`exec/tape/strs.rs`). `None` for every other call.
#[cfg(test)]
pub(crate) fn quick_id_n(lc: &[u8], argc: usize) -> Option<(u8, u32)> {
    if argc == 1 {
        return quick_id(lc).or_else(|| quick_fast_id(lc));
    }
    let id = match (lc, argc) {
        (b"strpos", 2 | 3) => QUICK_STRPOS,
        (b"substr", 2 | 3) => QUICK_SUBSTR,
        (b"max", 2) => QUICK_MAX,
        (b"min", 2) => QUICK_MIN,
        (b"in_array", 2 | 3) => QUICK_IN_ARRAY,
        (b"str_contains", 2) => QUICK_STR_CONTAINS,
        (b"str_starts_with", 2) => QUICK_STR_STARTS,
        (b"str_ends_with", 2) => QUICK_STR_ENDS,
        (b"array_key_exists", 2) => QUICK_KEY_EXISTS,
        (b"intdiv", 2) => QUICK_INTDIV,
        (b"fdiv", 2) => QUICK_FDIV,
        (b"fmod", 2) => QUICK_FMOD,
        (b"fpow", 2) => QUICK_FPOW,
        (b"hypot", 2) => QUICK_HYPOT,
        // (Two arguments: a character list, `quick_eval_2`.)
        (b"trim", 2) => QUICK_TRIM,
        (b"ltrim", 2) => QUICK_LTRIM,
        (b"rtrim", 2) => QUICK_RTRIM,
        _ => {
            std::hint::cold_path();
            return None;
        }
    };
    Some((id, frameless_flags(lc) >> flags::FRAMELESS_SHIFT))
}

/// Whether php-src itself compiles the call of the builtin named `lc` with
/// `argc` arguments to a `ZEND_FRAMELESS_ICALL_n` (its
/// `ZEND_FRAMELESS_FUNCTION`s of that arity): the arguments are then
/// compiled as expressions before the one op, which reads a variable among
/// them when it runs. The other functions with a frameless class here are
/// regular calls in php-src, whose `SEND`s copy each argument where it
/// stands (`compiler::specialise::spread_frameless_call_at`).
#[cfg(test)]
pub(crate) fn defers_like_php_src(lc: &[u8], argc: usize) -> bool {
    match frameless_flags(lc) >> flags::FRAMELESS_SHIFT {
        fl::DECHEX | fl::CASE | fl::IS_NUMERIC => argc == 1,
        fl::TRIM | fl::DIRNAME => argc == 1 || argc == 2,
        fl::STR_TEST | fl::MIN_MAX => argc == 2,
        fl::STRPOS | fl::SUBSTR | fl::STRSTR | fl::IN_ARRAY | fl::STRTR => argc == 2 || argc == 3,
        fl::STR_REPLACE => argc == 3,
        _ => false,
    }
}

/// What `strpos()` returns for a search result.
#[inline]
pub(crate) fn quick_pos(found: Option<i64>) -> Value {
    found.map_or(Value::Bool(false), Value::Int)
}

/// What `substr()` returns: `RETURN_STR_COPY(str)` for the whole string,
/// else `RETURN_STRINGL_FAST` (the shared empty and one-byte strings).
///
/// Always inlined into the two dispatchers: out of line, each call paid
/// five register saves and decoded the handle twice (`as_bytes`, `len`).
#[inline(always)]
#[allow(clippy::inline_always)] // see above
pub(crate) fn quick_substr(s: &ZStr, offset: i64, length: Option<i64>) -> Value {
    let bytes = s.as_bytes();
    let part = php_stdstr::search::substr(bytes, offset, length);
    Value::Str(if part.len() == bytes.len() {
        s.clone()
    } else {
        ZStr::init_fast(part)
    })
}

/// The result of the call of the function with id `id` ([`quick_id_n`])
/// with the two arguments `a` and `b`, as its handler computes it for
/// arguments of the types it is declared with, shape test included
/// ([`frameless_args`] for the id's class, of which this takes the common
/// part): `None` when the call needs its handler (another type, numbers of
/// mixed types for `max()` and `min()`).
#[cfg(test)]
pub(crate) fn quick_eval_2(id: u8, a: &Value, b: &Value) -> Option<Value> {
    use php_stdstr::search;
    // By the function first, then each argument's type by its type byte
    // (`Z_PARAM_STR`, `Z_PARAM_LONG`): no view of either argument, and
    // `None` (cold) for any other combination.
    let v = match id {
        QUICK_STRPOS => {
            let (h, n) = (a.as_str(), b.as_str());
            quick_pos(search::strpos_from_start(h?.as_bytes(), n?.as_bytes()))
        }
        QUICK_SUBSTR => quick_substr(a.as_str()?, b.as_int()?, None),
        // `ZEND_FRAMELESS_FUNCTION(max, 2)` / `(min, 2)` of two ints or two
        // floats: `max` keeps the first of two equal values, `min` the
        // second, and a NaN on either side gives the second.
        QUICK_MAX | QUICK_MIN => {
            let max = id == QUICK_MAX;
            if let (Some(l), Some(r)) = (a.as_int(), b.as_int()) {
                Value::Int(if (max && l >= r) || (!max && l < r) {
                    l
                } else {
                    r
                })
            } else {
                let (l, r) = (a.as_float()?, b.as_float()?);
                Value::Float(if (max && l >= r) || (!max && l < r) {
                    l
                } else {
                    r
                })
            }
        }
        QUICK_STR_CONTAINS => Value::Bool(search::str_contains(
            a.as_str()?.as_bytes(),
            b.as_str()?.as_bytes(),
        )),
        QUICK_STR_STARTS => Value::Bool(search::str_starts_with(
            a.as_str()?.as_bytes(),
            b.as_str()?.as_bytes(),
        )),
        QUICK_STR_ENDS => Value::Bool(search::str_ends_with(
            a.as_str()?.as_bytes(),
            b.as_str()?.as_bytes(),
        )),
        QUICK_IN_ARRAY => Value::Bool(in_array_loose(a, b.as_array()?)?),
        // (As `frameless_many`'s: a string key by the symbol table's rules,
        // `"1"` finding the int key.)
        QUICK_KEY_EXISTS => {
            let arr = b.as_array()?;
            if let Some(k) = a.as_str() {
                Value::Bool(arr.get_sym(k).is_some())
            } else {
                Value::Bool(arr.get_int(a.as_int()?).is_some())
            }
        }
        QUICK_INTDIV => Value::Int(a.as_int()?.checked_div(b.as_int()?)?),
        QUICK_FDIV..=QUICK_HYPOT => {
            let num = php_runtime::tymask::LONG | php_runtime::tymask::DOUBLE;
            if !a.ty_in(num) || !b.ty_in(num) {
                std::hint::cold_path();
                return None;
            }
            let (x, y) = (quick_f64(a), quick_f64(b));
            Value::Float(match id {
                QUICK_FDIV => x / y,
                QUICK_FMOD => php_stdstr::math::fmod(x, y),
                QUICK_FPOW => php_stdstr::math::fpow(x, y),
                _ => php_stdstr::math::hypot(x, y),
            })
        }
        QUICK_TRIM | QUICK_LTRIM | QUICK_RTRIM => {
            let (v, chars) = (a.as_str()?, b.as_str()?);
            if has_char_range(chars.as_bytes()) {
                std::hint::cold_path();
                return None;
            }
            let mode = match id {
                QUICK_TRIM => TrimMode::Both,
                QUICK_LTRIM => TrimMode::Left,
                _ => TrimMode::Right,
            };
            Value::Str(trim_chars(v, chars, mode))
        }
        _ => {
            std::hint::cold_path();
            return None;
        }
    };
    Some(v)
}

/// The float of an int or float (`Z_PARAM_DOUBLE`, no coercion notice).
#[cfg(test)]
#[allow(clippy::cast_precision_loss)]
fn quick_f64(v: &Value) -> f64 {
    match v.kind() {
        Kind::Int(i) => *i as f64,
        Kind::Float(f) => *f,
        _ => 0.0,
    }
}

/// [`quick_eval_2`] for three arguments: `None` as there, and for an offset
/// outside the haystack (the handler's `ValueError`).
#[cfg(test)]
pub(crate) fn quick_eval_3(id: u8, first: &Value, second: &Value, third: &Value) -> Option<Value> {
    use php_stdstr::search;
    // By the function, then the arguments' types by their type bytes (as
    // `quick_eval_2`).
    Some(match id {
        QUICK_STRPOS => {
            let (h, n, offset) = (first.as_str()?, second.as_str()?, third.as_int()?);
            quick_pos(search::strpos(h.as_bytes(), n.as_bytes(), offset).ok()?)
        }
        QUICK_SUBSTR => {
            let (s, offset) = (first.as_str()?, second.as_int()?);
            let length = if third.is_null() {
                None
            } else {
                Some(third.as_int()?)
            };
            quick_substr(s, offset, length)
        }
        QUICK_IN_ARRAY => {
            let haystack = second.as_array()?;
            if third.as_bool()? {
                Value::Bool(in_array_identical(first, haystack)?)
            } else {
                Value::Bool(in_array_loose(first, haystack)?)
            }
        }
        _ => return None,
    })
}

/// [`quick_eval_2`] or [`quick_eval_3`] by the number of arguments (one
/// argument: [`quick_eval`]): what the tests compare with the handlers.
#[cfg(test)]
pub(crate) fn quick_eval_n(id: u8, args: &[&Value]) -> Option<Value> {
    match args {
        [a, b] => quick_eval_2(id, a, b),
        [a, b, c] => quick_eval_3(id, a, b, c),
        _ => None,
    }
}

/// A strict `in_array()` of a null, bool, int, float or string needle: the
/// identity test of each element (behind a reference: the referenced
/// value), which for these types is a comparison of the same type's values
/// (`fast_is_identical_function`). `None` for any other needle and for a
/// reference being written.
///
/// String and int needles dispatch through [`ZArray::contains_str_strict`] and
/// [`ZArray::contains_int_strict`], which use the O(1) lazy side-index on
/// `IMMUTABLE_TAG` arrays (`len >= 8`, 2-hit promotion, persistent-allocated
/// so invisible to `memory_get_usage()` and `memory_limit`, full byte equality
/// for SHM `F_INTERNED | F_STATIC` vs request-interned strings, strict int/str
/// separation) and the const-stride / SSE2 packed scan otherwise.
///
/// Out of line, with a loop of its own for a string needle: inlined into
/// the tape's `frameless_quick_n`, whose other paths (the one-argument
/// trim and case conversions among them) keep many values in registers,
/// the loop saved and restored about a dozen of them around each
/// element's `memcmp` call (`in_array`('d', $five, true): 467 instructions
/// before those paths were added, 506 after).
#[inline(never)]
pub(crate) fn in_array_identical(needle: &Value, haystack: &ZArray) -> Option<bool> {
    match needle.kind() {
        Kind::Str(n) => return haystack.contains_str_strict(n),
        Kind::Int(n) => return haystack.contains_int_strict(*n),
        Kind::Undef | Kind::Null | Kind::Bool(_) | Kind::Float(_) => {}
        _ => {
            std::hint::cold_path();
            return None;
        }
    }
    let same = |v: &Value| match (needle.kind(), v.kind()) {
        (Kind::Undef | Kind::Null, Kind::Undef | Kind::Null) => true,
        (Kind::Bool(a), Kind::Bool(b)) => a == b,
        (Kind::Int(a), Kind::Int(b)) => a == b,
        #[allow(clippy::float_cmp)] // `Z_DVAL_P(op1) == Z_DVAL_P(op2)`
        (Kind::Float(a), Kind::Float(b)) => a == b,
        _ => false,
    };
    for v in haystack.values() {
        let hit = match v.kind() {
            Kind::Reference(r) => same(&*r.try_borrow()?),
            _ => same(v),
        };
        if hit {
            return Some(true);
        }
    }
    Some(false)
}

/// A loose `in_array()` (`==`) where no element needs a conversion: a
/// string needle among strings (`zend_fast_equal_strings`: the same
/// string, else equal bytes when either starts above `'9'`, so neither can
/// be numeric, else the numeric comparison of `zendi_smart_str_equals`) and
/// ints, an int needle among ints and strings
/// ([`php_runtime::ops::long_equals_str`]). `None` for any other needle or element
/// (references included): the handler compares those.
///
/// # Observability Invariant
///
/// - For string needles starting above `'9'` (non-empty, non-numeric,
///   non-whitespace-numeric), [`ZArray::contains_text_loose`] consults the
///   immutable-array side-index only when every element is a non-numeric
///   string (`all_non_numeric_strings && !has_bool_true && !has_float_zero &&
///   !has_null && !has_empty_str`), falling back to the linear loose scan
///   otherwise (handling `"foo" == true`, `"INF" == INF`, etc.).
/// - For int needles, [`ZArray::contains_int_in_ints`] consults the side-index
///   only when every element is `ty::LONG`, falling back to the linear loose
///   scan otherwise.
pub(crate) fn in_array_loose(needle: &Value, haystack: &ZArray) -> Option<bool> {
    match needle.kind() {
        Kind::Str(n) => {
            let x = n.as_bytes();
            if x.first().is_some_and(|&c| c > b'9') {
                // (No number: a string equals it only byte for byte.)
                return haystack.contains_text_loose(n);
            }
            for v in haystack.values() {
                let s = match v.kind() {
                    Kind::Str(s) => s,
                    Kind::Int(j) => {
                        if php_runtime::ops::long_equals_str(*j, x) {
                            return Some(true);
                        }
                        continue;
                    }
                    // `zend_compare`: an array is never equal to a string,
                    // null equals the empty string, a bool the string's
                    // truth value.
                    Kind::Array(_) => continue,
                    Kind::Null => {
                        if x.is_empty() {
                            return Some(true);
                        }
                        continue;
                    }
                    Kind::Bool(b) => {
                        if *b != (x.is_empty() || x == b"0") {
                            return Some(true);
                        }
                        continue;
                    }
                    _ => {
                        std::hint::cold_path();
                        return None;
                    }
                };
                if ZStr::ptr_eq(n, s) {
                    return Some(true);
                }
                let y = s.as_bytes();
                let equal = if y.first().is_some_and(|&c| c > b'9') {
                    x == y
                } else {
                    php_runtime::ops::smart_streq(x, y)
                };
                if equal {
                    return Some(true);
                }
            }
            Some(false)
        }
        Kind::Int(i) => {
            // An array of integers only: O(1) side-index on immutable all-int
            // arrays, else const-stride scan; loose `==` is identical to `===`.
            if let Some(found) = haystack.contains_int_in_ints(*i) {
                return Some(found);
            }
            for v in haystack.values() {
                match v.kind() {
                    Kind::Int(j) if i == j => return Some(true),
                    // `zend_compare` of an int: never equal to an array.
                    Kind::Int(_) | Kind::Array(_) => {}
                    Kind::Str(s) => {
                        if php_runtime::ops::long_equals_str(*i, s.as_bytes()) {
                            return Some(true);
                        }
                    }
                    // Null is 0, a bool the int's truth value, a float
                    // compared as `(double)` the int.
                    Kind::Null => {
                        if *i == 0 {
                            return Some(true);
                        }
                    }
                    Kind::Bool(b) => {
                        if *b == (*i != 0) {
                            return Some(true);
                        }
                    }
                    #[allow(clippy::cast_precision_loss, clippy::float_cmp)]
                    Kind::Float(f) => {
                        if *i as f64 == *f {
                            return Some(true);
                        }
                    }
                    _ => {
                        std::hint::cold_path();
                        return None;
                    }
                }
            }
            Some(false)
        }
        _ => None,
    }
}

impl Vm {}

impl Vm {}

impl Vm {}

#[cfg(test)]
mod tests {
    use super::{fl, frameless_args, frameless_call, frameless_flags};
    #[allow(unused_imports)]
    use php_runtime::{KeyOwned, KeyRef, Kind, KindMut, Owned};

    use crate::compiler::{special_builtin_bit, SPECIAL_BUILTINS};
    use crate::func::Func;
    use crate::opcode::type_mask;
    use crate::vm::{PendingCall, Vm};
    use php_runtime::{Value, ZStr};

    #[test]
    fn frameless_calls_need_error_free_arities_and_accepted_scalars() {
        let vm = Vm::new(&crate::VmOptions::default(), Box::new(std::io::sink()));
        let call = |name: &str, args: Vec<Value>| {
            let Some(Func::Builtin(b)) = vm.functions.get(&ZStr::from(name)).cloned() else {
                panic!("{name} is a core builtin");
            };
            let mut call = PendingCall::new(Func::Builtin(b.clone()));
            call.args = args.into_iter().collect();
            (b, call)
        };
        let frameless = |name: &str, args: Vec<Value>| {
            let (b, call) = call(name, args);
            frameless_call(&b, &call)
        };
        let s = |v: &str| Value::Str(ZStr::from(v));
        assert!(frameless("abs", vec![Value::Int(-1)]));
        assert!(frameless("abs", vec![Value::Float(-1.5)]));
        // zpp would coerce (or deprecate): the frame is needed.
        assert!(!frameless("abs", vec![s("1")]));
        assert!(!frameless("abs", vec![Value::Bool(true)]));
        assert!(!frameless("abs", vec![Value::Null]));
        assert!(frameless("ord", vec![s("a")]));
        assert!(!frameless("ord", vec![s("")]));
        assert!(!frameless("ord", vec![s("ab")]));
        assert!(frameless("chr", vec![Value::Int(65)]));
        assert!(!frameless("chr", vec![Value::Int(256)]));
        assert!(frameless("strpos", vec![s("abc"), s("b")]));
        // An offset inside the haystack cannot fail; one outside throws
        // the `ValueError` whose trace shows the frame.
        assert!(frameless("strpos", vec![s("abc"), s("b"), Value::Int(1)]));
        assert!(frameless("strpos", vec![s("abc"), s("b"), Value::Int(-3)]));
        assert!(!frameless("strpos", vec![s("abc"), s("b"), Value::Int(4)]));
        assert!(!frameless("strpos", vec![s("abc"), s("b"), Value::Int(-4)]));
        assert!(frameless("substr", vec![s("abc"), Value::Int(1)]));
        assert!(frameless(
            "substr",
            vec![s("abc"), Value::Int(1), Value::Null]
        ));
        assert!(!frameless("substr", vec![s("abc"), s("1")]));
        assert!(frameless("trim", vec![s(" a ")]));
        assert!(!frameless("trim", vec![s(" a "), s("a..b")]));
        assert!(!frameless("str_repeat", vec![s("a"), Value::Int(2)]));
        let arr = Value::Array(php_runtime::ZArray::new());
        assert!(!frameless("substr", vec![arr, Value::Int(1)]));
        let (b, mut dynamic) = call("abs", vec![Value::Int(1)]);
        dynamic.dynamic = true;
        assert!(!frameless_call(&b, &dynamic));
        let (b, mut named) = call("abs", vec![Value::Int(1)]);
        named.has_named = true;
        assert!(!frameless_call(&b, &named));
        let (b, mut ctor) = call("abs", vec![Value::Int(1)]);
        ctor.is_ctor = true;
        assert!(!frameless_call(&b, &ctor));
        let (b, mut magic) = call("abs", vec![Value::Int(1)]);
        magic.set_magic_name(Some(ZStr::from("abs")));
        assert!(!frameless_call(&b, &magic));
        // An emptied cold part is no obstacle; a named argument is.
        let (b, mut emptied) = call("abs", vec![Value::Int(1)]);
        emptied.named_mut().push((ZStr::from("x"), Value::Int(1)));
        assert!(!frameless_call(&b, &emptied));
        drop(emptied.take_named());
        assert!(emptied.extra.is_some() && !emptied.has_extra());
        assert!(frameless_call(&b, &emptied));
    }

    /// `quick_eval_n` of several arguments gives what the function's
    /// handler gives, for every argument list it answers, and answers none
    /// the handler reports about or converts.
    #[test]
    #[allow(clippy::too_many_lines)] // a table of calls
    fn quick_results_of_several_arguments_are_the_handlers() {
        use super::{defers_like_php_src, quick_eval_n, quick_id_n};
        use crate::func::Args;
        let mut vm = Vm::new(&crate::VmOptions::default(), Box::new(std::io::sink()));
        let s = |v: &str| Value::Str(ZStr::from(v));
        let ints = || {
            Value::Array(php_runtime::ZArray::from_values([
                Value::Int(3),
                Value::Int(1),
                Value::Int(2),
            ]))
        };
        let mixed = || {
            Value::Array(php_runtime::ZArray::from_values([
                Value::Null,
                Value::Bool(false),
                Value::Int(1),
                Value::Float(1.5),
                Value::Str(ZStr::from("2")),
            ]))
        };
        // Strings, one behind a reference, and an int among them.
        let letters = || {
            Value::Array(php_runtime::ZArray::from_values([
                Value::Str(ZStr::from("a")),
                Value::Str(ZStr::from("bc")),
                Value::Int(1),
                Value::Reference(php_runtime::PhpRef::new(Value::Str(ZStr::from("r")))),
                Value::Str(ZStr::from("d")),
                Value::Str(ZStr::from("")),
            ]))
        };
        // Strings only.
        let strs = |vals: &[&str]| {
            Value::Array(php_runtime::ZArray::from_values(
                vals.iter().map(|v| Value::Str(ZStr::from(*v))),
            ))
        };
        let t = Value::Bool(true);
        // A string by its bytes (two handles of one content may differ in
        // what else they record).
        let show = |v: &Value| match v.kind() {
            Kind::Str(s) => format!("string {:?}", s.as_bytes()),
            _ => format!("{v:?}"),
        };
        let cases: Vec<(&str, Vec<Value>)> = vec![
            ("strpos", vec![s("hello world"), s("o")]),
            ("strpos", vec![s("hello world"), s("o"), Value::Int(5)]),
            ("strpos", vec![s("hello world"), s("o"), Value::Int(-3)]),
            ("strpos", vec![s("hello world"), s("wor"), Value::Int(0)]),
            ("strpos", vec![s("hello"), s("")]),
            ("strpos", vec![s("hello"), s(""), Value::Int(5)]),
            ("strpos", vec![s("hello"), s("z")]),
            ("strpos", vec![s(""), s("")]),
            ("substr", vec![s("hello"), Value::Int(1)]),
            ("substr", vec![s("hello"), Value::Int(-2)]),
            ("substr", vec![s("hello"), Value::Int(9)]),
            ("substr", vec![s("hello"), Value::Int(-9)]),
            ("substr", vec![s("hello"), Value::Int(4)]),
            ("substr", vec![s("hello"), Value::Int(5)]),
            ("substr", vec![s("hello"), Value::Int(1), Value::Int(1)]),
            ("substr", vec![s("hello"), Value::Int(0), Value::Int(5)]),
            ("substr", vec![s("hello"), Value::Int(0), Value::Int(50)]),
            ("substr", vec![s("hello"), Value::Int(1), Value::Int(-1)]),
            ("substr", vec![s("hello"), Value::Int(1), Value::Int(-9)]),
            ("substr", vec![s("hello"), Value::Int(-9), Value::Int(-9)]),
            ("substr", vec![s("hello"), Value::Int(2), Value::Int(0)]),
            ("substr", vec![s("hello"), Value::Int(2), Value::Null]),
            ("substr", vec![s(""), Value::Int(0), Value::Int(1)]),
            ("max", vec![Value::Int(1), Value::Int(2)]),
            ("max", vec![Value::Int(2), Value::Int(2)]),
            ("max", vec![Value::Int(-3), Value::Int(-7)]),
            ("min", vec![Value::Int(1), Value::Int(2)]),
            ("min", vec![Value::Int(2), Value::Int(2)]),
            ("min", vec![Value::Int(i64::MAX), Value::Int(i64::MIN)]),
            ("max", vec![Value::Float(1.5), Value::Float(-1.5)]),
            ("max", vec![Value::Float(0.0), Value::Float(-0.0)]),
            ("max", vec![Value::Float(-0.0), Value::Float(0.0)]),
            ("max", vec![Value::Float(f64::NAN), Value::Float(1.0)]),
            ("max", vec![Value::Float(1.0), Value::Float(f64::NAN)]),
            ("min", vec![Value::Float(1.5), Value::Float(-1.5)]),
            ("min", vec![Value::Float(0.0), Value::Float(-0.0)]),
            ("min", vec![Value::Float(-0.0), Value::Float(0.0)]),
            ("min", vec![Value::Float(f64::NAN), Value::Float(1.0)]),
            ("min", vec![Value::Float(1.0), Value::Float(f64::NAN)]),
            ("in_array", vec![Value::Int(2), ints(), t.clone()]),
            ("in_array", vec![Value::Int(7), ints(), t.clone()]),
            ("in_array", vec![s("2"), ints(), t.clone()]),
            ("in_array", vec![s("2"), mixed(), t.clone()]),
            ("in_array", vec![Value::Null, mixed(), t.clone()]),
            ("in_array", vec![Value::Null, ints(), t.clone()]),
            ("in_array", vec![Value::Bool(false), mixed(), t.clone()]),
            ("in_array", vec![Value::Bool(true), mixed(), t.clone()]),
            ("in_array", vec![Value::Float(1.5), mixed(), t.clone()]),
            ("in_array", vec![Value::Float(1.0), mixed(), t.clone()]),
            ("in_array", vec![Value::Int(1), mixed(), t.clone()]),
            ("in_array", vec![s("d"), letters(), t.clone()]),
            ("in_array", vec![s("x"), letters(), t.clone()]),
            ("in_array", vec![s("bb"), letters(), t.clone()]),
            ("in_array", vec![s(""), letters(), t.clone()]),
            ("in_array", vec![s("r"), letters(), t.clone()]),
            ("in_array", vec![s("1"), letters(), t.clone()]),
            ("in_array", vec![s("d"), ints(), t.clone()]),
            // A loose `in_array()` of strings among strings, ints among
            // ints (numeric strings compare as numbers).
            ("in_array", vec![Value::Int(1), ints(), Value::Bool(false)]),
            ("in_array", vec![Value::Int(9), ints()]),
            ("in_array", vec![s("r"), strs(&["a", "bc", "r", ""])]),
            (
                "in_array",
                vec![s("x"), strs(&["a", "bc"]), Value::Bool(false)],
            ),
            ("in_array", vec![s("1e0"), strs(&["a", "1"])]),
            ("in_array", vec![s(" 1"), strs(&["01"])]),
            ("in_array", vec![s("1"), strs(&[])]),
            ("trim", vec![s("xxabxx"), s("x")]),
            ("trim", vec![s("abc"), s("")]),
            ("ltrim", vec![s("  \tab "), s(" \t")]),
            ("rtrim", vec![s("ab\0\0"), s("\0")]),
            ("rtrim", vec![s("aaa"), s("a")]),
            ("str_contains", vec![s("hello"), s("ell")]),
            ("str_contains", vec![s("hello"), s("")]),
            ("str_contains", vec![s("hello"), s("elx")]),
            ("str_starts_with", vec![s("hello"), s("he")]),
            ("str_starts_with", vec![s("hello"), s("lo")]),
            ("str_starts_with", vec![s("hello"), s("")]),
            ("str_ends_with", vec![s("hello"), s("lo")]),
            ("str_ends_with", vec![s("hello"), s("he")]),
            ("str_ends_with", vec![s(""), s("")]),
        ];
        for (name, args) in cases {
            let (id, class) =
                quick_id_n(name.as_bytes(), args.len()).unwrap_or_else(|| panic!("{name}"));
            assert_eq!(
                class,
                frameless_flags(name.as_bytes()) >> crate::func::flags::FRAMELESS_SHIFT,
                "{name}"
            );
            let refs: Vec<&Value> = args.iter().collect();
            let quick = quick_eval_n(id, &refs).unwrap_or_else(|| panic!("{name} {args:?}"));
            // The handler's arguments, as a call passes them: the declared
            // defaults of the omitted ones behind the sent ones.
            let Some(Func::Builtin(b)) = vm.functions.get(&ZStr::from(name)).cloned() else {
                panic!("{name} is a core builtin");
            };
            let mut values = args.clone();
            let mut passed = vec![true; values.len()];
            while let Some(d) = vm.builtin_default(&b, values.len()) {
                values.push(d);
                passed.push(false);
            }
            let mut a = Args {
                values: values.into(),
                passed: passed.into(),
                named: Vec::new(),
                this: None,
                called: None,
                func: Some(b.clone()),
            };
            // As `ZEND_FRAMELESS_ICALL_*`'s fallback runs it, bare: the
            // quick result is the frameless form, and `min`/`max` of two
            // arguments differ from a framed call on ties and NaN.
            let saved = std::mem::replace(
                &mut vm.zend_bare_icall,
                crate::vm::BareIcall {
                    func: std::rc::Rc::as_ptr(&b),
                    depth: vm.frames.len(),
                    caller: vm.current_execute_data,
                    args: a.values.as_ptr(),
                    n: a.values.len(),
                },
            );
            let theirs = (b.handler)(&mut vm, &mut a);
            vm.zend_bare_icall = saved;
            let Ok(theirs) = theirs else {
                panic!("{name} {args:?} threw");
            };
            assert_eq!(show(&quick), show(&theirs), "{name} {args:?}");
        }
        // What the handler reports about, converts or compares loosely.
        let declined: Vec<(&str, Vec<Value>)> = vec![
            ("strpos", vec![s("abc"), s("b"), Value::Int(4)]),
            ("strpos", vec![s("abc"), s("b"), Value::Int(-4)]),
            ("strpos", vec![s("abc"), Value::Int(1)]),
            ("substr", vec![s("abc"), s("1")]),
            ("substr", vec![Value::Int(123), Value::Int(1)]),
            ("max", vec![Value::Int(1), Value::Float(2.0)]),
            ("max", vec![s("a"), s("b")]),
            ("min", vec![Value::Float(1.0), Value::Int(2)]),
            (
                "in_array",
                vec![Value::Float(1.0), ints(), Value::Bool(false)],
            ),
            ("in_array", vec![Value::Bool(true), letters()]),
            ("in_array", vec![ints(), ints(), t.clone()]),
            ("str_contains", vec![s("abc"), Value::Int(1)]),
            ("trim", vec![s("abc"), s("a..c")]),
            ("trim", vec![s("abc"), Value::Int(1)]),
        ];
        for (name, args) in declined {
            let (id, _) =
                quick_id_n(name.as_bytes(), args.len()).unwrap_or_else(|| panic!("{name}"));
            let refs: Vec<&Value> = args.iter().collect();
            assert!(quick_eval_n(id, &refs).is_none(), "{name} {args:?}");
        }
        // Other arities and functions have no id.
        for (name, argc) in [("max", 3), ("in_array", 4), ("strpos", 4), ("trim", 3)] {
            assert!(quick_id_n(name.as_bytes(), argc).is_none(), "{name}/{argc}");
        }
        assert_eq!(quick_id_n(b"ord", 1), super::quick_id(b"ord"));
        // php-src's own frameless functions, by arity.
        for (name, argc, yes) in [
            ("substr", 2, true),
            ("substr", 3, true),
            ("max", 2, true),
            ("max", 3, false),
            ("in_array", 3, true),
            ("str_replace", 3, true),
            ("trim", 1, true),
            ("abs", 1, false),
            ("ord", 1, false),
            ("sqrt", 1, false),
            ("intdiv", 2, false),
            ("strlen", 1, false),
        ] {
            assert_eq!(
                defers_like_php_src(name.as_bytes(), argc),
                yes,
                "{name}/{argc}"
            );
        }
    }

    #[test]
    fn registration_stores_the_frameless_class_in_the_flags() {
        use crate::func::flags;
        let mut vm = Vm::new(&crate::VmOptions::default(), Box::new(std::io::sink()));
        vm.register_function(
            "in_array(mixed $needle, array $haystack, bool $strict = false): bool",
            |_vm, _a| Ok(Value::Bool(false)),
        );
        vm.register_function("unrelated(int $n): int", |_vm, _a| Ok(Value::Int(0)));
        let class_of = |name: &str| match vm.functions.get(&ZStr::from(name)) {
            Some(Func::Builtin(b)) => (b.flags & flags::FRAMELESS) >> flags::FRAMELESS_SHIFT,
            _ => panic!("{name} is registered"),
        };
        assert_eq!(class_of("in_array"), fl::IN_ARRAY);
        assert_eq!(class_of("abs"), fl::ABS);
        assert_eq!(class_of("strtolower"), fl::CASE);
        assert_eq!(class_of("unrelated"), 0);
        assert_eq!(class_of("strlen"), fl::STRLEN);
        assert_eq!(class_of("is_string"), fl::TYPE_TEST);
        assert_eq!(class_of("count"), fl::COUNT);
        // Distinct, non-zero classes that fit the five flag bits.
        let names: &[&[u8]] = &[
            b"abs",
            b"dechex",
            b"strtolower",
            b"trim",
            b"dirname",
            b"is_numeric",
            b"ord",
            b"chr",
            b"strpos",
            b"str_contains",
            b"max",
            b"substr",
            b"strstr",
            b"in_array",
            b"str_replace",
            b"strtr",
            b"sqrt",
            b"fmod",
            b"log",
            b"round",
            b"intdiv",
            b"pi",
            b"is_string",
            b"strlen",
            b"count",
            b"array_key_exists",
        ];
        let mut seen = Vec::new();
        for name in names {
            let bits = frameless_flags(name);
            assert_ne!(bits, 0, "{}", String::from_utf8_lossy(name));
            assert_eq!(bits & !flags::FRAMELESS, 0);
            assert!(!seen.contains(&bits));
            seen.push(bits);
        }
        assert_eq!(frameless_flags(b"STRPOS"), 0);
        assert_eq!(frameless_flags(b"chop"), 0);
        assert_eq!(frameless_flags(b"implode"), 0);
        assert_eq!(frameless_flags(b"preg_match"), 0);
        assert_eq!(frameless_flags(b"ltrim"), frameless_flags(b"rtrim"));
        assert_eq!(frameless_flags(b"sqrt"), frameless_flags(b"floor"));
        assert_eq!(frameless_flags(b"pow"), 0);
        assert_eq!(frameless_flags(b"mt_rand"), 0);
        assert_eq!(frameless_flags(b"min"), frameless_flags(b"max"));
    }

    #[test]
    fn frameless_argument_shapes_exclude_every_error_path() {
        let s = |v: &str| Value::Str(ZStr::from(v));
        let i = |n: i64| Value::Int(n);
        let ok = |class: u32, args: &[Value]| frameless_args(class, args);
        // trim(): character lists with a `..` range can warn.
        assert!(ok(fl::TRIM, &[s(" a ")]));
        assert!(ok(fl::TRIM, &[s("xay"), s("xy")]));
        assert!(ok(fl::TRIM, &[s("xay"), s("")]));
        assert!(ok(fl::TRIM, &[s("xay"), s("a.b")]));
        assert!(!ok(fl::TRIM, &[s("xay"), s("a..z")]));
        assert!(!ok(fl::TRIM, &[s("xay"), s("..")]));
        assert!(!ok(fl::TRIM, &[s("xay"), i(1)]));
        // dirname(): levels below 1 throw.
        assert!(ok(fl::DIRNAME, &[s("/a/b")]));
        assert!(ok(fl::DIRNAME, &[s("/a/b"), i(2)]));
        assert!(!ok(fl::DIRNAME, &[s("/a/b"), i(0)]));
        assert!(!ok(fl::DIRNAME, &[s("/a/b"), s("2")]));
        // strpos(): the offset must be inside the haystack.
        assert!(ok(fl::STRPOS, &[s(""), s(""), i(0)]));
        assert!(!ok(fl::STRPOS, &[s(""), s(""), i(1)]));
        assert!(!ok(fl::STRPOS, &[s("ab"), s("b"), i(i64::MIN)]));
        assert!(!ok(fl::STRPOS, &[s("ab"), s("b"), Value::Null]));
        // in_array(): scalar needles; loose comparisons only with
        // silent elements of a short haystack, strict ones always.
        let mut vm = Vm::new(&crate::VmOptions::default(), Box::new(std::io::sink()));
        let std_class = vm.find_class(b"stdClass").expect("stdClass");
        let instance = vm.new_object(&std_class).expect("an instance");
        let obj = || Value::Object(instance.clone());
        let arr = |vals: Vec<Value>| Value::Array(php_runtime::ZArray::from_values(vals));
        assert!(ok(
            fl::IN_ARRAY,
            &[i(2), arr(vec![Value::Int(1), Value::Int(2)])]
        ));
        assert!(ok(
            fl::IN_ARRAY,
            &[s("a"), arr(vec![Value::Array(php_runtime::ZArray::new())])]
        ));
        assert!(!ok(fl::IN_ARRAY, &[i(2), arr(vec![obj()])]));
        assert!(ok(
            fl::IN_ARRAY,
            &[i(2), arr(vec![obj()]), Value::Bool(true)]
        ));
        assert!(!ok(
            fl::IN_ARRAY,
            &[i(2), arr(vec![obj()]), Value::Bool(false)]
        ));
        let by_ref = Value::Reference(php_runtime::PhpRef::new(obj()));
        assert!(!ok(fl::IN_ARRAY, &[i(2), arr(vec![by_ref])]));
        let scalar_ref = Value::Reference(php_runtime::PhpRef::new(Value::Int(2)));
        assert!(ok(fl::IN_ARRAY, &[i(2), arr(vec![scalar_ref])]));
        let long = arr((0..=32).map(Value::Int).collect());
        assert!(!ok(fl::IN_ARRAY, &[i(2), long.clone()]));
        assert!(ok(fl::IN_ARRAY, &[i(2), long, Value::Bool(true)]));
        assert!(!ok(fl::IN_ARRAY, &[arr(vec![]), arr(vec![])]));
        assert!(!ok(fl::IN_ARRAY, &[i(2), arr(vec![]), i(1)]));
        // str_replace(): the direct leaf declines a growing result over the limit.
        assert!(ok(fl::STR_REPLACE, &[s("ab"), s("c"), s("xabx")]));
        assert!(ok(fl::STR_REPLACE, &[s("ab"), s("cd"), s("xabx")]));
        assert!(ok(fl::STR_REPLACE, &[s("a"), s("cd"), s("xax")]));
        assert!(!ok(fl::STR_REPLACE, &[s("a"), s("b"), arr(vec![])]));
        let strs = |v: &[&str]| arr(v.iter().map(|x| Value::Str(ZStr::from(*x))).collect());
        assert!(ok(fl::STR_REPLACE, &[strs(&["`", "\""]), s(""), s("a`b")]));
        assert!(ok(
            fl::STR_REPLACE,
            &[strs(&["ab", "cd"]), s("x"), s("abcd")]
        ));
        assert!(!ok(
            fl::STR_REPLACE,
            &[strs(&["a", "cd"]), s("xy"), s("acd")]
        ));
        assert!(!ok(
            fl::STR_REPLACE,
            &[arr(vec![Value::Int(1)]), s(""), s("1")]
        ));
        // max()/min() of two scalars; strtr() of three strings.
        assert!(ok(fl::MIN_MAX, &[i(1), s("x")]));
        assert!(!ok(fl::MIN_MAX, &[i(1), arr(vec![])]));
        assert!(!ok(fl::MIN_MAX, &[i(1), i(2), i(3)]));
        assert!(ok(fl::STRTR, &[s("abc"), s("a"), s("b")]));
        // strtr(string, array) of scalar replacements (an array value
        // warns: "Array to string conversion").
        assert!(ok(fl::STRTR, &[s("abc"), arr(vec![])]));
        let pairs = |vals: Vec<Value>| {
            let mut t = php_runtime::HashTable::new();
            for (k, v) in [b"a", b"b"].iter().zip(vals) {
                let _ = t.insert(ZStr::from(&k[..]), v);
            }
            Value::Array(php_runtime::ZArray::from_table(t))
        };
        assert!(ok(
            fl::STRTR,
            &[
                s("abc"),
                pairs(vec![Value::Str(ZStr::from("x")), Value::Int(1)])
            ]
        ));
        assert!(!ok(
            fl::STRTR,
            &[
                s("abc"),
                pairs(vec![Value::Array(php_runtime::ZArray::new())])
            ]
        ));
        // An empty key warns.
        let mut t = php_runtime::HashTable::new();
        let _ = t.insert(ZStr::from(""), Value::Int(1));
        assert!(!ok(
            fl::STRTR,
            &[s("abc"), Value::Array(php_runtime::ZArray::from_table(t))]
        ));
        // Math: ints are widened silently; log() bases, round() modes and
        // intdiv() by zero or overflowing can fail.
        let f = |x: f64| Value::Float(x);
        assert!(ok(fl::FLOAT, &[i(4)]));
        assert!(ok(fl::FLOAT, &[f(-1.0)]));
        assert!(!ok(fl::FLOAT, &[s("4")]));
        assert!(!ok(fl::FLOAT, &[Value::Null]));
        assert!(!ok(fl::FLOAT, &[i(4), i(4)]));
        assert!(ok(fl::FLOAT2, &[i(4), f(2.0)]));
        assert!(!ok(fl::FLOAT2, &[i(4)]));
        assert!(ok(fl::LOG, &[i(8)]));
        assert!(!ok(fl::LOG, &[i(8), i(2)]));
        assert!(ok(fl::ROUND, &[f(1.5)]));
        assert!(ok(fl::ROUND, &[f(1.55), i(1)]));
        assert!(!ok(fl::ROUND, &[f(1.55), f(1.0)]));
        assert!(!ok(fl::ROUND, &[f(1.55), i(1), i(2)]));
        assert!(ok(fl::INTDIV, &[i(7), i(2)]));
        assert!(ok(fl::INTDIV, &[i(i64::MIN), i(1)]));
        assert!(!ok(fl::INTDIV, &[i(7), i(0)]));
        assert!(!ok(fl::INTDIV, &[i(i64::MIN), i(-1)]));
        assert!(!ok(fl::INTDIV, &[f(7.0), i(2)]));
        assert!(ok(fl::PI, &[]));
        assert!(!ok(fl::PI, &[i(1)]));
        // Unknown classes and gaps never run frameless.
        assert!(!ok(0, &[i(1)]));
        assert!(!ok(fl::ABS, &[Value::UNDEF]));
        assert!(!ok(fl::ABS, &[]));
    }

    #[test]
    fn frameless_calls_return_their_buffers_to_the_pools() {
        let mut vm = Vm::new(&crate::VmOptions::default(), Box::new(std::io::sink()));
        let pools = |vm: &Vm| {
            let mut sizes: Vec<_> = vm.call_bufs.args.iter().map(Vec::capacity).collect();
            sizes.sort_unstable();
            (
                sizes,
                vm.call_bufs.values.len(),
                vm.call_bufs.passed.len(),
                vm.call_bufs.args_pool.len(),
            )
        };
        let before = pools(&vm);
        let status = vm.run_script(
            br"<?php
$s = 'abc';
for ($i = 0; $i < 3; $i++) {
    strpos($s, 'b'); strpos($s, 'b', 1); trim($s); trim($s, 'ac'); substr($s, 1);
    abs(-$i); str_replace('a', 'b', $s); strtr($s, 'a', 'b'); dirname('/a/b', 2);
}
",
            "pools.php",
        );
        assert_eq!(status, 0);
        assert_eq!(pools(&vm), before);
        assert!(vm.call_bufs.args.iter().all(Vec::is_empty));
        assert!(vm.call_bufs.values.iter().all(Vec::is_empty));
        // The pooled argument records came back empty.
        assert!(vm
            .call_bufs
            .args_pool
            .iter()
            .all(|a| a.values.is_empty() && a.passed.is_empty() && a.func.is_none()));
    }

    /// Frameless calls made in place (`Vm::frameless_icall_in_place`):
    /// handler calls with and without literal defaults, the inline
    /// results of `abs()`, `ord()` and `chr()`, and arguments taken from
    /// variables, literals and temporaries, which the calls release (the
    /// variables are reused afterwards). Expected output from
    /// `/usr/bin/php8.5 -n`.
    #[test]
    fn frameless_calls_in_place_match_the_handlers() {
        use std::cell::RefCell;
        use std::io::Write;
        use std::rc::Rc;
        #[derive(Clone, Default)]
        struct Sink(Rc<RefCell<Vec<u8>>>);
        impl Write for Sink {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.borrow_mut().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let sink = Sink::default();
        let mut vm = Vm::new(&crate::VmOptions::default(), Box::new(sink.clone()));
        let status = vm.run_script(
            br#"<?php
$s = "hello world";
for ($i = 0; $i < 2; $i++) {
    echo strpos($s, "o"), " ", strpos($s, "o", 5), " ", ord("A"), " ", abs(-3), " ",
        chr(66), " ", substr($s, 6), " ", trim("  x  "), " ", round(2.5), " ",
        in_array(2, [1, 2]) ? "y" : "n", " ", str_replace("o", "0", $s), "\n";
}
function f($t) { return ord($t) + strpos($t . "z", "z"); }
echo f("a"), " ", $s, "\n";
"#,
            "t.php",
        );
        assert_eq!(status, 0);
        drop(vm);
        let out = String::from_utf8_lossy(&sink.0.borrow()).into_owned();
        assert_eq!(
            out,
            "4 7 65 3 B world x 3 y hell0 w0rld\n4 7 65 3 B world x 3 y hell0 w0rld\n98 hello world\n"
        );
    }

    /// `Op::FramelessICall` (`Vm::frameless_icall_op`): calls run in
    /// place, and declined ones (a reference, a coerced or invalid
    /// argument, an undefined variable, a `ValueError`) run as the call
    /// ops they replaced, with the builtin's frame in the trace. Expected
    /// output from `/usr/bin/php8.5 -n`.
    #[test]
    fn fused_frameless_calls_match_the_call_ops() {
        use std::cell::RefCell;
        use std::io::Write;
        use std::rc::Rc;
        #[derive(Clone, Default)]
        struct Sink(Rc<RefCell<Vec<u8>>>);
        impl Write for Sink {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.borrow_mut().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let run = |src: &str| {
            let sink = Sink::default();
            let mut vm = Vm::new(&crate::VmOptions::default(), Box::new(sink.clone()));
            let status = vm.run_script(src.as_bytes(), "t.php");
            assert_eq!(status, 0);
            drop(vm);
            let bytes = sink.0.borrow().clone();
            String::from_utf8_lossy(&bytes).into_owned()
        };
        let out = run(r#"<?php
function t($s, $n) {
    $r = [];
    $r[] = strpos($s, "o");
    $r[] = strpos($s, "o", 5);
    $r[] = substr($s, 6);
    $r[] = substr($s, 1, 3);
    $r[] = str_contains($s, "wor") ? "y" : "n";
    $r[] = trim("  x  ");
    $r[] = strtoupper($s);
    $r[] = in_array($n, [1, 2, 3]) ? "y" : "n";
    $r[] = max($n, 2);
    $r[] = str_replace("o", "0", $s);
    $ref = &$s;
    $r[] = strpos($s, "w");
    $r[] = strpos($n, "2");
    $r[] = var_export(@strpos($undef, "x"), true);
    echo implode(",", $r), "\n";
}
t("hello world", 2);
t("hello world", 2);
try { strpos([], "x"); } catch (TypeError $e) { echo $e->getMessage(), " ", $e->getLine(), "\n", $e->getTraceAsString(), "\n"; }
try { substr("abc", "x"); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
try { strpos("abc", "c", 9); } catch (ValueError $e) { echo $e->getMessage(), " ", $e->getLine(), "\n"; }
"#);
        assert_eq!(
            out,
            "4,7,world,ell,y,x,HELLO WORLD,y,2,hell0 w0rld,6,0,false\n\
             4,7,world,ell,y,x,HELLO WORLD,y,2,hell0 w0rld,6,0,false\n\
             strpos(): Argument #1 ($haystack) must be of type string, array given 22\n\
             #0 t.php(22): strpos(Array, 'x')\n\
             #1 {main}\n\
             substr(): Argument #2 ($offset) must be of type int, string given\n\
             strpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack) 24\n"
        );
        let out = run(r#"<?php declare(strict_types=1);
$s = "abc"; $n = 5;
echo strpos($s, "b"), "\n";
try { strpos($n, "5"); } catch (TypeError $e) { echo $e->getMessage(), " ", $e->getLine(), "\n"; }
"#);
        assert_eq!(
            out,
            "1\nstrpos(): Argument #1 ($haystack) must be of type string, int given 4\n"
        );
    }

    #[test]
    fn special_builtin_bits_are_distinct_and_lowercase() {
        let mut seen = 0u32;
        for name in SPECIAL_BUILTINS {
            assert_eq!(name.to_ascii_lowercase(), *name);
            let bit = special_builtin_bit(name.as_bytes()).expect("listed");
            assert_eq!(seen & bit, 0, "{name}");
            seen |= bit;
        }
        assert_eq!(special_builtin_bit(b"is_integer"), None);
        assert_eq!(special_builtin_bit(b"doubleval"), None);
        assert_eq!(special_builtin_bit(b"STRLEN"), None);
    }

    #[test]
    fn type_mask_matches_like_zend_type_check() {
        let s = Value::Str(ZStr::from("x"));
        assert!(type_mask::matches(type_mask::STRING, &s));
        assert!(type_mask::matches(type_mask::SCALAR, &s));
        assert!(!type_mask::matches(type_mask::ARRAY, &s));
        assert!(type_mask::matches(type_mask::NULL, &Value::Null));
        assert!(!type_mask::matches(type_mask::SCALAR, &Value::Null));
        assert!(type_mask::matches(type_mask::BOOL, &Value::Bool(false)));
        assert!(type_mask::matches(type_mask::INT, &Value::Int(0)));
        assert!(!type_mask::matches(type_mask::FLOAT, &Value::Int(0)));
        assert!(type_mask::matches(type_mask::FLOAT, &Value::Float(0.5)));
        let r = Value::Reference(php_runtime::PhpRef::new(Value::Int(3)));
        assert!(type_mask::matches(type_mask::INT, &r));
        assert!(!type_mask::matches(type_mask::STRING, &r));
    }
}
