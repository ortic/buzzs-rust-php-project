// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! `UConverter`.

use php_runtime::{Kind, Owned};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

use php_intl::converter::{self as lib, CallbackValue, PhpCallbacks, UConverter};
use php_intl::IntlError;
use php_runtime::{Obj, ObjWeak, PhpRef, Value, ZArray, ZStr};
use php_vm::ext::{Args, NativeFn, VmResult};
use php_vm::Vm;

use crate::core::{self, s};
use crate::locale::text;
use crate::vmbridge;

thread_local! {
    /// The conversions in progress, innermost last.
    static CONVERTING: RefCell<Vec<Converting>> = const { RefCell::new(Vec::new()) };
}

/// A `convert()` in progress. The converter is out of its object while ICU
/// runs, so its callbacks work on a second one with the same encodings
/// and substitution characters.
struct Converting {
    obj: Obj,
    /// The source and the destination encoding.
    encodings: [Option<String>; 2],
    subst: Option<Vec<u8>>,
    /// The result of the default callback before any `setSubstChars()`.
    default: DefaultResult,
    /// The converter of the callbacks, made when one needs it.
    second: Option<Second>,
    /// The arguments of the callbacks' `setSubstChars()` calls, repeated
    /// on the converter itself when the conversion is over.
    set_subst: Vec<Vec<u8>>,
}

/// [`Converting::second`]: closing it calls no callback (`REASON_CLOSE`).
struct Second {
    cnv: Box<UConverter>,
    closing: Rc<Cell<bool>>,
}

impl Drop for Second {
    fn drop(&mut self) {
        self.closing.set(true);
    }
}

impl Second {
    fn new(c: &Converting) -> Self {
        let closing = Rc::new(Cell::new(false));
        let cb = PhpCb(c.obj.downgrade(), closing.clone());
        let mut cnv = Box::new(UConverter::new_empty(Some(Box::new(cb))));
        let [src, dest] = &c.encodings;
        if let Some(e) = src {
            cnv.set_source_encoding(e);
        }
        if let Some(e) = dest {
            cnv.set_destination_encoding(e);
        }
        if let Some(s) = &c.subst {
            cnv.set_subst_chars(s);
        }
        let _ = cnv.take_errors();
        Self { cnv, closing }
    }
}

/// The innermost conversion of `o` in progress.
fn with_converting<T>(o: &Obj, f: impl FnOnce(&mut Converting) -> T) -> Option<T> {
    CONVERTING.with(|d| d.borrow_mut().iter_mut().rev().find(|c| &c.obj == o).map(f))
}

/// Runs `f` on the converter of `o`: in a callback, on
/// [`Converting::second`]. (`f` calls no callback.)
fn with_cnv<T>(o: &Obj, f: impl FnOnce(&mut UConverter) -> T) -> Option<T> {
    if !is_converting(o) {
        return core::with::<UConverter, _>(o, |c| f(c));
    }
    with_converting(o, |c| {
        let mut second = c.second.take().unwrap_or_else(|| Second::new(c));
        let r = f(&mut second.cnv);
        c.second = Some(second);
        r
    })
}

/// What `parent::toUCallback()` returns: the value and the new `$error`.
type DefaultResult = (CallbackValue, Option<i64>);

/// The PHP side: calls the object's `toUCallback`/`fromUCallback`.
/// (Weakly held: the object owns the converter that owns this.) Nothing
/// is called once the flag is set.
struct PhpCb(ObjWeak, Rc<Cell<bool>>);

impl std::fmt::Debug for PhpCb {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PhpCb")
    }
}

fn to_cb_value(v: &Value) -> CallbackValue {
    match v.deref().into_owned() {
        Owned::Undef | Owned::Null => CallbackValue::Null,
        Owned::Int(i) => CallbackValue::Int(i),
        Owned::Str(z) => CallbackValue::Str(z.as_bytes().to_vec()),
        Owned::Array(arr) => CallbackValue::Array(arr.values().map(to_cb_value).collect()),
        _ => CallbackValue::Other,
    }
}

impl PhpCb {
    fn call(
        &self,
        method: &str,
        args: Vec<Value>,
        err_ref: &PhpRef,
        error: &mut i64,
    ) -> CallbackValue {
        if self.1.get() || vmbridge::has_pending() {
            return CallbackValue::Undef;
        }
        let Some(o) = self.0.upgrade() else {
            return CallbackValue::Undef;
        };
        let r = vmbridge::with_vm(|vm| vm.call_method_by_name(&o, method, args));
        if let Owned::Int(e) = err_ref.get().into_owned() {
            *error = e;
        } else if let Some(Ok(_)) = &r {
            *error =
                vmbridge::with_vm(|vm| vm.value_to_int(&err_ref.get()).unwrap_or(0)).unwrap_or(0);
        }
        match r {
            Some(Ok(v)) => to_cb_value(&v),
            Some(Err(t)) => {
                vmbridge::set_pending(t);
                CallbackValue::Undef
            }
            None => CallbackValue::Undef,
        }
    }
}

impl PhpCallbacks for PhpCb {
    fn to_u_callback(
        &mut self,
        reason: i64,
        source: &[u8],
        code_units: &[u8],
        error: &mut i64,
    ) -> CallbackValue {
        let err = PhpRef::new(Value::Int(*error));
        let args = vec![
            Value::Int(reason),
            Value::Str(ZStr::from(source)),
            Value::Str(ZStr::from(code_units)),
            Value::Reference(err.clone()),
        ];
        self.call("toUCallback", args, &err, error)
    }

    fn from_u_callback(
        &mut self,
        reason: i64,
        source: &[i64],
        code_point: i64,
        error: &mut i64,
    ) -> CallbackValue {
        let err = PhpRef::new(Value::Int(*error));
        let args = vec![
            Value::Int(reason),
            Value::Array(ZArray::from_values(source.iter().map(|&c| Value::Int(c)))),
            Value::Int(code_point),
            Value::Reference(err.clone()),
        ];
        self.call("fromUCallback", args, &err, error)
    }
}

/// The `create_object` hook: the converter exists before the constructor.
pub(crate) fn create(vm: &mut Vm, o: &Obj) -> VmResult<()> {
    core::create(vm, o)?;
    let subclass = php_vm::object::class_of(o).lc_name.as_bytes() != b"uconverter";
    let cb: Option<Box<dyn PhpCallbacks>> = if subclass {
        Some(Box::new(PhpCb(o.downgrade(), Rc::default())))
    } else {
        None
    };
    core::set_data(o, UConverter::new_empty(cb));
    Ok(())
}

/// Records the converter's logged errors on `o` (`intl_errors_set`).
fn flush(vm: &mut Vm, o: Option<&Obj>, errs: Vec<IntlError>) -> VmResult<()> {
    for e in errs {
        core::record(vm, o, &e)?;
    }
    Ok(())
}

/// Closes the converters `o` replaced, which calls a subclass's callbacks
/// with `REASON_CLOSE`.
fn close_replaced(vm: &mut Vm, o: &Obj) -> VmResult<()> {
    let old = core::with::<UConverter, _>(o, UConverter::take_replaced).unwrap_or_default();
    if old.is_empty() {
        return Ok(());
    }
    vmbridge::enter(vm, || drop(old))
}

fn take_errors(o: &Obj) -> Vec<IntlError> {
    with_cnv(o, |c| c.take_errors()).unwrap_or_default()
}

/// Whether `o` is in `convert()`, i.e. one of its callbacks is running.
fn is_converting(o: &Obj) -> bool {
    CONVERTING.with(|d| d.borrow().iter().any(|c| &c.obj == o))
}

/// `php_converter_throw_failure(U_INVALID_STATE_ERROR)`.
fn in_progress(vm: &mut Vm, o: &Obj, what: &str) -> VmResult<()> {
    let message = format!("Cannot {what} while conversion is in progress");
    let e = IntlError::new(php_intl::UErrorCode::INVALID_STATE_ERROR, message);
    core::record(vm, Some(o), &e)
}

fn construct(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let o = a.this_obj();
    core::reset_global();
    if is_converting(&o) {
        in_progress(vm, &o, "reinitialize converter")?;
        return Ok(Value::Null);
    }
    let dest = a.opt(0).map(|v| {
        if let Owned::Str(z) = v.into_owned() {
            text(&z)
        } else {
            String::new()
        }
    });
    let src = a.opt(1).map(|v| {
        if let Owned::Str(z) = v.into_owned() {
            text(&z)
        } else {
            String::new()
        }
    });
    let r = core::with::<UConverter, _>(&o, |c| c.construct(dest.as_deref(), src.as_deref()));
    close_replaced(vm, &o)?;
    let _g = core::CtorGuard::new();
    match r {
        Some(Err(errs)) => flush(vm, Some(&o), errs)?,
        _ => flush(vm, Some(&o), take_errors(&o))?,
    }
    Ok(Value::Null)
}

fn reset_obj(o: &Obj) {
    core::with_obj_error(o, php_intl::ErrorState::reset);
    core::reset_global();
}

fn set_encoding(vm: &mut Vm, a: &Args, dest: bool) -> VmResult<Value> {
    let o = a.this_obj();
    reset_obj(&o);
    if is_converting(&o) {
        in_progress(vm, &o, "change encoding")?;
        return Ok(Value::Bool(false));
    }
    let enc = text(&a.str(0));
    let ok = core::with::<UConverter, _>(&o, |c| {
        if dest {
            c.set_destination_encoding(&enc)
        } else {
            c.set_source_encoding(&enc)
        }
    })
    .unwrap_or(false);
    flush(vm, Some(&o), take_errors(&o))?;
    close_replaced(vm, &o)?;
    Ok(Value::Bool(ok))
}

fn set_source_encoding(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    set_encoding(vm, a, false)
}

fn set_destination_encoding(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    set_encoding(vm, a, true)
}

fn get_encoding(vm: &mut Vm, a: &Args, dest: bool) -> VmResult<Value> {
    let o = a.this_obj();
    reset_obj(&o);
    let r = with_cnv(&o, |c| {
        if dest {
            c.destination_encoding()
        } else {
            c.source_encoding()
        }
    })
    .flatten();
    flush(vm, Some(&o), take_errors(&o))?;
    Ok(match r {
        None => Value::Null,
        Some(Ok(n)) => s(n),
        Some(Err(())) => Value::Bool(false),
    })
}

fn get_source_encoding(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    get_encoding(vm, a, false)
}

fn get_destination_encoding(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    get_encoding(vm, a, true)
}

fn get_type(a: &Args, dest: bool) -> Value {
    let o = a.this_obj();
    reset_obj(&o);
    with_cnv(&o, |c| {
        if dest {
            c.destination_type()
        } else {
            c.source_type()
        }
    })
    .flatten()
    .map_or(Value::Null, Value::Int)
}

fn get_source_type(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    Ok(get_type(a, false))
}

fn get_destination_type(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    Ok(get_type(a, true))
}

fn set_subst_chars(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let o = a.this_obj();
    reset_obj(&o);
    let chars = a.str(0);
    let ok = with_cnv(&o, |c| c.set_subst_chars(chars.as_bytes())).unwrap_or(false);
    with_converting(&o, |c| c.set_subst.push(chars.as_bytes().to_vec()));
    flush(vm, Some(&o), take_errors(&o))?;
    Ok(Value::Bool(ok))
}

fn get_subst_chars(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let o = a.this_obj();
    reset_obj(&o);
    let r = with_cnv(&o, |c| c.subst_chars()).flatten();
    flush(vm, Some(&o), take_errors(&o))?;
    Ok(match r {
        None => Value::Null,
        Some(Ok(v)) => Value::Str(ZStr::from(v)),
        Some(Err(())) => Value::Bool(false),
    })
}

fn cb_value(v: CallbackValue) -> Value {
    match v {
        CallbackValue::Undef | CallbackValue::Null | CallbackValue::Other => Value::Null,
        CallbackValue::Int(i) => Value::Int(i),
        CallbackValue::Str(b) => Value::Str(ZStr::from(b)),
        CallbackValue::Array(items) => {
            Value::Array(ZArray::from_values(items.into_iter().map(cb_value)))
        }
    }
}

/// `toUCallback`/`fromUCallback` default implementation.
fn default_callback(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let o = a.this_obj();
    let reason = a.int(0);
    let unchanged = with_converting(&o, |c| {
        (c.second.is_none() && (0..=lib::reason::IRREGULAR).contains(&reason))
            .then(|| c.default.clone())
    });
    let r = if let Some(r) = unchanged.flatten() {
        r
    } else {
        let r = with_cnv(&o, |c| c.default_callback(reason));
        flush(vm, Some(&o), take_errors(&o))?;
        r.unwrap_or((CallbackValue::Null, None))
    };
    if let Some(e) = r.1 {
        a.set_ref(3, Value::Int(e));
    }
    Ok(cb_value(r.0))
}

fn convert(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let o = a.this_obj();
    reset_obj(&o);
    let st = a.str(0);
    let reverse = a.bool(1);
    // The intermediate UTF-16 buffer.
    if !core::reserve(2 * st.len()) {
        return Ok(Value::Bool(false));
    }
    // The payload leaves the object while ICU (and PHP callbacks) run.
    // (A callback's own `convert()` takes the callbacks' converter.)
    if is_converting(&o) {
        let second = with_converting(&o, |c| c.second.take().unwrap_or_else(|| Second::new(c)));
        let Some(mut second) = second else {
            return Ok(Value::Bool(false));
        };
        let (r, set_subst) = with_callbacks(vm, &o, &mut second.cnv, |c| {
            c.convert(st.as_bytes(), reverse)
        });
        with_converting(&o, |c| {
            c.set_subst.extend(set_subst);
            c.second = Some(second);
        });
        return converted(vm, &o, r);
    }
    let Some(mut boxed) = core::take_data(&o) else {
        return Ok(Value::Bool(false));
    };
    let Some(cnv) = boxed.downcast_mut::<UConverter>() else {
        core::set_boxed(&o, boxed);
        return Ok(Value::Bool(false));
    };
    let (r, _) = with_callbacks(vm, &o, cnv, |c| c.convert(st.as_bytes(), reverse));
    core::set_boxed(&o, boxed);
    converted(vm, &o, r)
}

/// What ICU gave, and the errors logged meanwhile.
type Logged<T> = VmResult<(T, Vec<IntlError>)>;

/// Runs `f`, which may call PHP callbacks, on `cnv`, out of its object `o`
/// for the time. Also returns the callbacks' `setSubstChars()` arguments,
/// applied to `cnv` by now.
fn with_callbacks<T>(
    vm: &mut Vm,
    o: &Obj,
    cnv: &mut UConverter,
    f: impl FnOnce(&mut UConverter) -> T,
) -> (Logged<T>, Vec<Vec<u8>>) {
    let entry = Converting {
        obj: o.clone(),
        encodings: [cnv.source_encoding(), cnv.destination_encoding()]
            .map(|e| e.and_then(Result::ok)),
        subst: cnv.subst_chars().and_then(Result::ok),
        default: cnv.default_callback(lib::reason::UNASSIGNED),
        second: None,
        set_subst: Vec::new(),
    };
    let _ = cnv.take_errors();
    CONVERTING.with(|d| d.borrow_mut().push(entry));
    let r = vmbridge::enter(vm, || f(cnv));
    let entry = CONVERTING.with(|d| d.borrow_mut().pop());
    let errs = cnv.take_errors();
    let set_subst = entry.map(|mut e| std::mem::take(&mut e.set_subst));
    let set_subst = set_subst.unwrap_or_default();
    for s in &set_subst {
        cnv.set_subst_chars(s);
    }
    let _ = cnv.take_errors();
    (r.map(|r| (r, errs)), set_subst)
}

/// `convert()`'s return value.
fn converted(vm: &mut Vm, o: &Obj, r: Logged<Option<Vec<u8>>>) -> VmResult<Value> {
    let (r, errs) = r?;
    if r.as_ref().is_some_and(|v| !core::reserve(v.len())) {
        return Ok(Value::Bool(false));
    }
    flush(vm, Some(o), errs)?;
    Ok(r.map_or(Value::Bool(false), |v| Value::Str(ZStr::from(v))))
}

fn reason_text(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    match lib::reason_text(a.int(0)) {
        Ok(t) => Ok(s(t)),
        Err(e) => Err(core::throw_engine(vm, a, e, 0)),
    }
}

fn transcode(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    core::reset_global();
    let opts = a.opt(3);
    let get = |k: &str| -> Option<ZStr> {
        match &opts.as_ref().map(Value::kind) {
            Some(Kind::Array(arr)) => match arr
                .get_str(k.as_bytes())
                .map(Value::deref)
                .map(Value::into_owned)
            {
                Some(Owned::Str(z)) => Some(z),
                _ => None,
            },
            _ => None,
        }
    };
    let (fs, ts) = (get("from_subst"), get("to_subst"));
    if !core::reserve(2 * a.str(0).len()) {
        return Ok(Value::Bool(false));
    }
    let r = lib::transcode(
        a.str(0).as_bytes(),
        &text(&a.str(1)),
        &text(&a.str(2)),
        fs.as_ref().map(ZStr::as_bytes),
        ts.as_ref().map(ZStr::as_bytes),
    );
    match r {
        Ok((v, notes)) => {
            if !core::reserve(v.len()) {
                return Ok(Value::Bool(false));
            }
            flush(vm, None, notes)?;
            Ok(Value::Str(ZStr::from(v)))
        }
        Err(e) => core::fail_with(vm, a, None, e, 0, Value::Bool(false)),
    }
}

fn get_error_message(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let o = a.this_obj();
    Ok(s(core::obj_error(&o).get_message()))
}

fn get_available(_vm: &mut Vm, _a: &mut Args) -> VmResult<Value> {
    core::reset_global();
    Ok(Value::Array(ZArray::from_values(
        lib::get_available().into_iter().map(s),
    )))
}

fn get_aliases(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    core::reset_global();
    match lib::get_aliases(&text(&a.str(0))) {
        Ok(v) => Ok(Value::Array(ZArray::from_values(v.into_iter().map(s)))),
        Err(e) => core::fail_with(vm, a, None, e, 0, Value::Bool(false)),
    }
}

fn get_standards(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    core::reset_global();
    match lib::get_standards() {
        Ok(v) => Ok(Value::Array(ZArray::from_values(v.into_iter().map(s)))),
        Err(e) => core::fail_with(vm, a, None, e, 0, Value::Null),
    }
}

/// `php_converter_free_object`: closing the ICU converters (source, then
/// destination) fires a subclass's callbacks with `REASON_CLOSE`. The
/// object is still there for the callbacks.
pub(crate) fn destruct(vm: &mut Vm, o: &Obj) -> VmResult<()> {
    let Some(payload) = core::take_data(o) else {
        return Ok(());
    };
    vmbridge::enter(vm, || drop(payload))
}

/// `php_converter_clone_object`.
pub(crate) fn clone(vm: &mut Vm, old: &Obj, new: &Obj) -> VmResult<()> {
    create(vm, new)?;
    let copy = |from: &UConverter| {
        core::take_data(new).map(|mut boxed| {
            let r = boxed
                .downcast_mut::<UConverter>()
                .map_or(Ok(()), |c| c.clone_from_converter(from));
            (boxed, r)
        })
    };
    let copied = if is_converting(old) {
        // (In a callback: a copy of the callbacks' converter.)
        let second = with_converting(old, |c| c.second.take().unwrap_or_else(|| Second::new(c)));
        let Some(mut second) = second else {
            return Ok(());
        };
        let (r, set_subst) = with_callbacks(vm, old, &mut second.cnv, |c| copy(c));
        with_converting(old, |c| {
            c.set_subst.extend(set_subst);
            c.second = Some(second);
        });
        r
    } else {
        let Some(mut boxed) = core::take_data(old) else {
            return Ok(());
        };
        let r = match boxed.downcast_mut::<UConverter>() {
            Some(cnv) => with_callbacks(vm, old, cnv, |c| copy(c)).0,
            None => Ok((None, Vec::new())),
        };
        core::set_boxed(old, boxed);
        r
    };
    if let Some((boxed, r)) = copied?.0 {
        core::set_boxed(new, boxed);
        if r.is_err() {
            return Err(vm.throw("Error", "Failed to clone UConverter"));
        }
    }
    Ok(())
}

/// Handlers by stub key.
pub(crate) fn handlers() -> Vec<(&'static str, NativeFn)> {
    vec![
        ("UConverter::__construct", construct),
        ("UConverter::convert", convert),
        ("UConverter::fromUCallback", default_callback),
        ("UConverter::toUCallback", default_callback),
        ("UConverter::getAliases", get_aliases),
        ("UConverter::getAvailable", get_available),
        (
            "UConverter::getDestinationEncoding",
            get_destination_encoding,
        ),
        ("UConverter::getDestinationType", get_destination_type),
        ("UConverter::getErrorCode", core::get_error_code),
        ("UConverter::getErrorMessage", get_error_message),
        ("UConverter::getSourceEncoding", get_source_encoding),
        ("UConverter::getSourceType", get_source_type),
        ("UConverter::getStandards", get_standards),
        ("UConverter::getSubstChars", get_subst_chars),
        ("UConverter::reasonText", reason_text),
        (
            "UConverter::setDestinationEncoding",
            set_destination_encoding,
        ),
        ("UConverter::setSourceEncoding", set_source_encoding),
        ("UConverter::setSubstChars", set_subst_chars),
        ("UConverter::transcode", transcode),
    ]
}
