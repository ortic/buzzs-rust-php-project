// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Reading and writing places (`$a[..]->b[..]`): the equivalent of Zend's
//! `FETCH_DIM_*`, `FETCH_OBJ_*`, `ASSIGN_DIM`, `ASSIGN_OBJ`, `UNSET_*`,
//! `ISSET_ISEMPTY_*` handlers.
//!
//! A write walks the place in one go: inside one container (a variable, a
//! property slot, a static property or a reference) the walk works on
//! `&mut Value` and collects diagnostics; when it reaches an object it
//! releases all borrows and continues with the object handlers, which may
//! run user code (`__get`, `offsetGet`, ...).
//!
//! php-src runs one opcode per segment (`FETCH_DIM_W`, ..., `ASSIGN_DIM`)
//! and raises each diagnostic where it arises, holding the container
//! (`GC_ADDREF`) and giving the write up when the error handler freed or
//! shared it. Collected diagnostics are only equivalent while no error
//! handler can observe them: with one set, a walk stops at each such
//! diagnostic (`Step::Pause`), the VM raises it with the container held and
//! walks again past it ([`Vm::run_live`]). Undefined compiled variables
//! used as offsets or as the assigned value are read when the walk gets to
//! them, as the opcodes read their operands ([`PendingRead`]).

use crate::exec::KeyCtx;
use crate::held::Operand;
use crate::object;
use crate::opcode::FetchMode;
use crate::props::PropLookup;
use crate::vm::{Throw, Vm, VmResult};
use php_runtime::{ops, ArrayKey, BinaryOp, Obj, PhpRef, Value, ZArray, ZStr};
use php_runtime::{KeyRef, Kind, KindMut, Owned};
use std::cell::RefCell;
use std::rc::Rc;

/// A resolved place base.
#[derive(Clone)]
pub(crate) enum RBase {
    /// A static property slot.
    Cell(Rc<RefCell<Value>>),
    /// An undefined variable-variable (read contexts).
    Undef,
}

/// A resolved path segment.
#[derive(Clone, Debug)]
pub(crate) enum RSeg {
    /// `[key]`
    Dim(Value),
    /// `[]`
    Append,
    /// `->name`
    Prop(ZStr),
    /// The end of a fetch for writing (`ZEND_FETCH_DIM_W`,
    /// `ZEND_FETCH_OBJ_W` on C's ops): the walk stops at the container the
    /// segment before it reached, its slot's pointer the result
    /// (`IS_INDIRECT`), or the value itself when it is a temporary or an
    /// object reached through a handler.
    Here,
}

/// A write operation applied at the end of a path.
pub(crate) enum WOp {
    Assign(Value),
    /// Read the current value for a read-modify-write (creates missing
    /// elements with a warning).
    FetchRw,
    /// `place op= v` (`ZEND_ASSIGN_DIM_OP` / `ZEND_ASSIGN_OBJ_OP`): walks
    /// like [`WOp::FetchRw`] once, so offset diagnostics and object
    /// handlers run a single time. Object handlers at the last segment
    /// read, operate and write back themselves; a final slot inside a
    /// container yields its current value (`Step::Done`) and is then
    /// written by a silent second walk (see `Vm::finish_native`).
    AssignOp(BinaryOp, Value),
    MakeRef,
    AssignRef(Value),
    Unset,
    /// `place = $cv` where `$cv` is a reference to null, false or an array:
    /// `ZEND_ASSIGN_DIM` reads `OP_DATA` only after fetching the container
    /// for writing, so the value is read at the final slot (see
    /// [`Vm::descend_slot_deref`]). Boxed: rare, and `WOp` stays small.
    AssignDeref(Box<DeferredRead>),
}

/// The source of a [`WOp::AssignDeref`] and what the walk found.
pub(crate) struct DeferredRead {
    /// The reference whose value is assigned.
    src: PhpRef,
    /// Whether the container is that value: the walk then holds it for
    /// writing when it reaches the final slot. (Known before the walk, not
    /// asked of [`PhpRef::try_borrow`]: a release build tracks no borrows.)
    own: bool,
    hit: DeferredHit,
    /// The value replaced, kept until the walk is over (see
    /// [`apply_final`]).
    old: Value,
}

/// Where a [`WOp::AssignDeref`] walk left the assignment.
enum DeferredHit {
    /// Not reached the final slot, or the value was assigned there (the
    /// source was not a container on the walked path).
    None,
    /// The source is the container ([`DeferredRead::own`]): a placeholder
    /// was stored in the final slot, which then receives a handle to the
    /// source's array (`$t = &$a; $a[] = $t;`).
    Slot,
    /// The final slot is this reference: the source's value is assigned
    /// through it once the walk is over ([`Step::RefAssign`]).
    Ref(PhpRef),
}

impl WOp {
    /// Turns a [`WOp::AssignDeref`] into a plain assignment of the source's
    /// current value (an object handler continues the walk, or the walk is
    /// over), releasing the source handle without making it a GC root.
    pub(crate) fn resolve_deferred(self) -> WOp {
        match self {
            WOp::AssignDeref(d) => {
                let DeferredRead { src, hit, .. } = *d;
                if let DeferredHit::Ref(r) = hit {
                    crate::gc::release_duplicate(Value::Reference(r));
                }
                let v = src.get();
                crate::gc::release_duplicate(Value::Reference(src));
                WOp::Assign(v)
            }
            other => other,
        }
    }
}

/// How a static property base is fetched for writing, for the check of
/// its set visibility (`zend_asymmetric_property_has_set_access`).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum StaticWrite {
    /// `ZEND_ASSIGN_STATIC_PROP`: "Cannot modify".
    Assign,
    /// Compound assignment, increment/decrement, reference binding or
    /// taking: "Cannot indirectly modify".
    Indirect,
    /// `FETCH_STATIC_PROP_W`/`_RW` of a container: an object passes.
    Fetch,
    /// `FETCH_STATIC_PROP_UNSET` of a container: an object or an
    /// uninitialized property passes.
    FetchUnset,
}

/// Deferred diagnostics: (level bits, message).
type Diags = Vec<(i64, String)>;

/// Errors raised inside a container walk (converted to exceptions later).
pub(crate) enum WalkErr {
    Error(String),
    TypeError(String),
    /// A string offset is assigned an object: its string conversion
    /// (`zval_try_get_string_func`, maybe `__toString()`) needs the VM, so
    /// the walk stops after the offset checks and the caller converts the
    /// value and writes its first byte with a silent second walk.
    StringOffsetObject,
}

/// Result of walking inside a container.
pub(crate) enum Step {
    /// Finished with a result value.
    Done(Value),
    /// Reached an object at segment `i` (or the value of a property).
    Obj(Obj, usize),
    /// A container error.
    Err(WalkErr),
    /// An assignment through a reference, performed once the walk has let
    /// go of its containers: the reference may hold one of them
    /// (`$a['k'] = null` where `$a['k']` is `&$a`), and a typed one
    /// (`zend_assign_to_typed_ref`) may run code.
    RefAssign(PhpRef, Value),
    /// A walk in [`Mode::Live`] stopped at a diagnostic for the VM to
    /// raise ([`Vm::run_live`]). Boxed: rare, and `Step` stays small.
    Pause(Box<Pause>),
}

/// Where a live walk stopped.
pub(crate) enum Pause {
    /// A diagnostic in the middle of an array fetch, raised with the
    /// (separated) array `held` the way php-src holds it (`GC_ADDREF`).
    /// The walk resumes past phase `phase` of segment `seg`.
    Fetch {
        seg: usize,
        phase: u8,
        level: i64,
        msg: String,
        held: ZArray,
        check: Check,
    },
    /// A final assignment to a string offset that raises a diagnostic
    /// (`zend_assign_to_string_offset`).
    Str(StrAssign),
}

/// What php-src checks after a [`Pause::Fetch`] diagnostic.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Check {
    /// `zend_false_to_array_deprecated`: the fetch is given up when the
    /// handler freed the new array (`GC_DELREF(ht) == 0`); an exception
    /// does not stop the fetch, only the opcodes after it.
    False,
    /// `slow_index_convert_w`, `zend_undefined_index_write`: given up when
    /// the handler freed the array (`GC_DELREF(ht) == 0`) or captured it
    /// (any new reference: `GC_DELREF(ht) != 1`); modifying the index
    /// string in an error handler does not abandon the write.
    Index,
    /// The assigned value's "Undefined variable" warning at the final
    /// slot: given up when the array was freed (php-src would write into
    /// freed memory); the null is still stored after an exception.
    Value,
}

/// The parts of a string offset assignment raising diagnostics: the
/// separated string `held`, the offset (`undef_dim` when it is an
/// undefined variable) and the value (`undef_value` likewise).
pub(crate) struct StrAssign {
    held: ZStr,
    /// The segment whose container is the string.
    seg: usize,
    dim: Value,
    undef_dim: Option<ZStr>,
    value: Value,
    undef_value: Option<ZStr>,
}

/// How a walk treats the diagnostics php-src raises in the middle of a
/// fetch (see [`site`]).
#[derive(Clone, Copy)]
enum Mode {
    /// Collect them for the caller to raise afterwards: nothing can observe
    /// the walk (no error handler is set).
    Defer,
    /// Stop at the first one past phase `phase` of segment `seg` (the
    /// earlier ones were raised already).
    Live { seg: usize, phase: u8 },
    /// The error handler threw at phase `phase` of segment `seg`: that
    /// fetch completes as php-src's does with `EG(exception)` set (later
    /// diagnostics are not raised, an offset conversion gives the fetch up).
    Unwind { seg: usize, phase: u8 },
}

/// What a walk does at a diagnostic (see [`Mode`]).
#[derive(Clone, Copy)]
enum Site {
    Defer,
    Skip,
    Pause,
    Suppressed,
}

/// The phases of one segment's fetch, in php-src's order: the `false`
/// container's conversion, the undefined-variable offset, its conversion,
/// the missing key of a read-modify-write, the assigned value, a string
/// offset assignment.
const PH_FALSE: u8 = 1;
const PH_UNDEF: u8 = 2;
const PH_KEY: u8 = 3;
const PH_UNDEF_KEY: u8 = 4;
const PH_VALUE: u8 = 5;
const PH_STR: u8 = 6;

thread_local! {
    /// The mode of the walk in progress; set by [`Vm::run_live`] around each
    /// walk it runs, `Defer` otherwise (user code never runs inside a walk).
    static MODE: std::cell::Cell<Mode> = const { std::cell::Cell::new(Mode::Defer) };
}

/// What the walk does at the diagnostic of `phase` of segment `i`.
#[cold]
fn site(i: usize, phase: u8) -> Site {
    match MODE.with(std::cell::Cell::get) {
        Mode::Defer => Site::Defer,
        Mode::Live { seg, phase: p } | Mode::Unwind { seg, phase: p } if (i, phase) <= (seg, p) => {
            Site::Skip
        }
        Mode::Live { .. } => Site::Pause,
        Mode::Unwind { .. } => Site::Suppressed,
    }
}

/// Runs `f` (a walk) in `mode`.
fn with_mode<R>(mode: Mode, f: impl FnOnce() -> R) -> R {
    let saved = MODE.with(|m| m.replace(mode));
    let r = f();
    MODE.with(|m| m.set(saved));
    r
}

/// A [`Pause::Fetch`] step.
fn pause(seg: usize, phase: u8, level: i64, msg: String, held: ZArray, check: Check) -> Step {
    Step::Pause(Box::new(Pause::Fetch {
        seg,
        phase,
        level,
        msg,
        held,
        check,
    }))
}

/// The segment index of a [`PendingRead`] of the assigned value.
const VALUE: usize = usize::MAX;

/// An undefined compiled variable a write walk reads when it gets to it:
/// the offset of segment `seg` (`$a[$u][...] = v`: `FETCH_DIM_W` and
/// `ASSIGN_DIM` read it once they have the container, so its warning
/// follows the earlier fetches' diagnostics and is not raised for a
/// scalar container), or ([`VALUE`]) the assigned value (`ASSIGN_DIM` and
/// `ASSIGN_OBJ` read `OP_DATA` once they have the slot or the object).
/// Registered for the walk over the `len` segments at `segs` (see [`Segs`]).
struct PendingRead {
    segs: *const RSeg,
    len: usize,
    seg: usize,
    name: ZStr,
}

thread_local! {
    /// The pending reads of the write walks in progress.
    static PENDING_READS: RefCell<Vec<PendingRead>> = const { RefCell::new(Vec::new()) };
}

/// Whether any write walk has a pending read.
#[inline]
fn reads_pending() -> bool {
    PENDING_READS.with(|p| p.try_borrow().is_ok_and(|p| !p.is_empty()))
}

/// Takes the name of the variable pending for segment `seg` ([`VALUE`]:
/// the assigned value) of the walk over `segs`.
#[cold]
fn take_pending(segs: &[RSeg], seg: usize) -> Option<ZStr> {
    PENDING_READS.with(|p| {
        let mut p = p.try_borrow_mut().ok()?;
        let at = p.iter().position(|r| {
            std::ptr::eq(r.segs, segs.as_ptr()) && r.len == segs.len() && r.seg == seg
        })?;
        Some(p.swap_remove(at).name)
    })
}

/// A place's resolved segments ([`Vm::resolve_place`]); the reads pending
/// for a walk over them are dropped with them.
pub(crate) struct Segs {
    v: Vec<RSeg>,
    reads: bool,
}

impl Segs {
    /// Registers a pending read of `name` for segment `seg` ([`VALUE`]: the
    /// assigned value) of a walk over these segments.
    fn add_read(&mut self, seg: usize, name: ZStr) {
        let r = PendingRead {
            segs: self.v.as_ptr(),
            len: self.v.len(),
            seg,
            name,
        };
        if PENDING_READS
            .with(|p| p.try_borrow_mut().map(|mut p| p.push(r)))
            .is_ok()
        {
            self.reads = true;
        }
    }
}

impl std::ops::Deref for Segs {
    type Target = [RSeg];

    fn deref(&self) -> &[RSeg] {
        &self.v
    }
}

impl Drop for Segs {
    fn drop(&mut self) {
        if self.reads {
            let ptr = self.v.as_ptr();
            let _ = PENDING_READS.try_with(|p| {
                if let Ok(mut p) = p.try_borrow_mut() {
                    p.retain(|r| !std::ptr::eq(r.segs, ptr));
                }
            });
        }
    }
}

/// What [`Vm::run_live`] leaves to its caller.
enum Live {
    /// The walk got to its end: the step to finish and the diagnostics it
    /// collected.
    Walked(Step, Diags),
    /// The operation is over (given up, continued on a temporary, or
    /// thrown).
    Over(VmResult<Value>),
}

const E_WARNING: i64 = 2;
const E_DEPRECATED: i64 = 8192;

const FALSE_TO_ARRAY: &str = "Automatic conversion of false to array is deprecated";

/// Converts an array key for a write/read context without the VM (pure);
/// diagnostics are deferred.
pub(crate) fn key_of(v: &Value, diags: &mut Diags, ctx: KeyCtx) -> Result<ArrayKey, WalkErr> {
    Ok(match v.kind() {
        Kind::Int(i) => ArrayKey::Int(*i),
        Kind::Str(s) => ArrayKey::from_zstr(s),
        Kind::Undef | Kind::Null => {
            diags.push((
                E_DEPRECATED,
                "Using null as an array offset is deprecated, use an empty string instead".into(),
            ));
            ArrayKey::Str(ZStr::empty())
        }
        Kind::Bool(b) => ArrayKey::Int(i64::from(*b)),
        Kind::Float(d) => {
            let d = *d;
            if d.is_nan() || d.is_infinite() {
                diags.push((
                    E_WARNING,
                    format!(
                        "The float {} is not representable as an int, cast occurred",
                        php_runtime::float::format_double(d, -1, false)
                    ),
                ));
                // zend_dval_to_lval_safe(): NAN passes ZEND_DOUBLE_FITS_LONG, so it also
                // reports the precision loss after the warning.
                if d.is_nan() {
                    diags.push((
                        E_DEPRECATED,
                        "Implicit conversion from float NAN to int loses precision".into(),
                    ));
                }
                ArrayKey::Int(0)
            } else {
                let l = php_runtime::convert::dval_to_lval_silent(d);
                #[allow(clippy::cast_precision_loss, clippy::float_cmp)]
                if !crate::typecheck::fits_long(d) {
                    diags.push((
                        E_WARNING,
                        format!(
                            "The float {} is not representable as an int, cast occurred",
                            php_runtime::float::format_double(d, -1, false)
                        ),
                    ));
                } else if l as f64 != d {
                    diags.push((
                        E_DEPRECATED,
                        format!(
                            "Implicit conversion from float {} to int loses precision",
                            php_runtime::float::format_double(d, -1, false)
                        ),
                    ));
                }
                ArrayKey::Int(l)
            }
        }
        Kind::Resource(r) => {
            diags.push((
                E_WARNING,
                format!(
                    "Resource ID#{} used as offset, casting to integer ({})",
                    r.handle(),
                    r.handle()
                ),
            ));
            ArrayKey::Int(r.handle())
        }
        Kind::Reference(r) => return key_of(&r.get(), diags, ctx),
        Kind::Array(_) | Kind::Object(_) => {
            let tn = crate::typecheck::given_type(v);
            return Err(WalkErr::TypeError(match ctx {
                KeyCtx::Isset => format!("Cannot access offset of type {tn} in isset or empty"),
                KeyCtx::Unset => format!("Cannot unset offset of type {tn} on array"),
                // Array literals too (`zend_illegal_array_offset_access`);
                // "Illegal offset type" is only the compile-time error.
                _ => format!("Cannot access offset of type {tn} on array"),
            }));
        }
    })
}

fn undefined_key_msg(k: &ArrayKey) -> String {
    match k.kind() {
        KeyRef::Int(i) => format!("Undefined array key {i}"),
        KeyRef::Str(s) => format!(
            "Undefined array key \"{}\"",
            crate::errors::diag(s.as_bytes())
        ),
    }
}

/// String offset conversion (`zend_check_string_offset`). `unset` is the
/// `BP_VAR_UNSET` fetch type: no leading-numeric warning, and illegal
/// offsets report "Cannot unset string offsets".
fn string_offset(dim: &Value, diags: &mut Diags, unset: bool) -> Result<i64, WalkErr> {
    match dim.kind() {
        Kind::Int(i) => Ok(*i),
        Kind::Str(s) => {
            if let Some(n) = php_runtime::numeric::is_numeric_string_ex(s.as_bytes(), true) {
                if let php_runtime::numeric::Number::Int(i) = n.value {
                    if n.trailing_data && !unset {
                        diags.push((
                            E_WARNING,
                            format!("Illegal string offset \"{}\"", s.to_string_lossy()),
                        ));
                    }
                    return Ok(i);
                }
            }
            if unset {
                std::hint::cold_path();
                return Err(WalkErr::Error("Cannot unset string offsets".into()));
            }
            Err(WalkErr::TypeError(
                "Cannot access offset of type string on string".to_string(),
            ))
        }
        Kind::Float(d) => {
            diags.push((E_WARNING, "String offset cast occurred".into()));
            Ok(php_runtime::convert::dval_to_lval_silent(*d))
        }
        Kind::Undef | Kind::Null | Kind::Bool(_) => {
            diags.push((E_WARNING, "String offset cast occurred".into()));
            Ok(match dim.kind() {
                Kind::Bool(true) => 1,
                _ => 0,
            })
        }
        Kind::Reference(r) => string_offset(&r.get(), diags, unset),
        _ if unset => Err(WalkErr::Error("Cannot unset string offsets".into())),
        _ => Err(WalkErr::TypeError(format!(
            "Cannot access offset of type {} on string",
            crate::typecheck::given_type(dim)
        ))),
    }
}

/// String offset conversion of a quiet read (`zend_fetch_dimension_address_read`
/// with `BP_VAR_IS`): casts are silent and a non-numeric string gives
/// `None`, but a leading-numeric string still warns and an illegal offset
/// type still throws.
fn string_offset_is(dim: &Value, diags: &mut Diags) -> Result<Option<i64>, WalkErr> {
    use php_runtime::numeric::Number;
    match dim.kind() {
        Kind::Int(i) => Ok(Some(*i)),
        Kind::Str(s) => match php_runtime::numeric::is_numeric_string_ex(s.as_bytes(), true) {
            Some(n) => match n.value {
                Number::Int(i) => {
                    if n.trailing_data {
                        diags.push((
                            E_WARNING,
                            format!("Illegal string offset \"{}\"", s.to_string_lossy()),
                        ));
                    }
                    Ok(Some(i))
                }
                Number::Float(_) => Ok(None),
            },
            None => Ok(None),
        },
        Kind::Float(d) => Ok(Some(php_runtime::convert::dval_to_lval_silent(*d))),
        Kind::Bool(b) => Ok(Some(i64::from(*b))),
        Kind::Undef | Kind::Null => Ok(Some(0)),
        Kind::Reference(r) => string_offset_is(&r.get(), diags),
        _ => Err(WalkErr::TypeError(format!(
            "Cannot access offset of type {} on string",
            crate::typecheck::given_type(dim)
        ))),
    }
}

/// A string container in a write walk. Only a final plain assignment
/// writes (`zend_assign_to_string_offset`); every other context checks the
/// offset first (`zend_check_string_offset`, with its warnings) and then
/// throws the context's error: `zend_use_new_element_for_string`,
/// `ZEND_UNSET_DIM`'s "Cannot unset string offsets" and
/// `zend_wrong_string_offset_error`.
#[cold]
fn string_container_step(
    v: &mut php_runtime::Slot,
    segs: &[RSeg],
    i: usize,
    wop: &mut WOp,
    diags: &mut Diags,
) -> Step {
    // A by-reference fetch on C's ops ends at `Here`: its error is the reference's.
    let last = i + 1 == segs.len()
        || (matches!(segs.get(i + 1), Some(RSeg::Here)) && matches!(wop, WOp::MakeRef));
    let unset = matches!(wop, WOp::Unset);
    if unset && last {
        return Step::Err(WalkErr::Error("Cannot unset string offsets".into()));
    }
    let RSeg::Dim(dim) = &segs[i] else {
        return Step::Err(WalkErr::Error(
            "[] operator not supported for strings".into(),
        ));
    };
    // `zend_check_string_offset` reads an undefined-variable offset (its
    // warning, then "String offset cast occurred").
    let undef_dim = if dim.is_null() {
        take_pending(segs, i)
    } else {
        None
    };
    if last {
        let val = match wop {
            WOp::Assign(val) => Some(val.clone()),
            // (`$t = &$s; $s[0] = $t;`: this very string.)
            WOp::AssignDeref(d) if d.own => Some((**v).clone()),
            WOp::AssignDeref(d) => Some(d.src.get()),
            _ => None,
        };
        if let Some(val) = val {
            let undef_value = if matches!(&wop, WOp::Assign(v) if v.is_null()) {
                take_pending(segs, VALUE)
            } else {
                None
            };
            let quiet = undef_dim.is_none()
                && undef_value.is_none()
                && dim.ty_in(php_runtime::tymask::LONG)
                && matches!(val.kind(), Kind::Str(s) if s.len() == 1);
            if !quiet && matches!(site(i, PH_STR), Site::Pause) {
                // `zend_assign_to_string_offset` separates the string and
                // holds it across each diagnostic: the VM raises them
                // (`Vm::live_string_assign`).
                if let KindMut::Str(mut s) = v.kind_mut() {
                    if s.is_interned() || s.refcount() != 1 {
                        *s = ZStr::new(s.as_bytes());
                    }
                    return Step::Pause(Box::new(Pause::Str(StrAssign {
                        held: s.clone(),
                        seg: i,
                        dim: dim.clone(),
                        undef_dim,
                        value: val,
                        undef_value,
                    })));
                }
            }
            if let Some(name) = undef_dim {
                diags.push((E_WARNING, crate::exec::undefined_var_msg(&name)));
            }
            return match assign_string_offset(v, dim, &val, diags, undef_value.as_ref()) {
                Ok(r) => Step::Done(r),
                Err(e) => Step::Err(e),
            };
        }
    }
    if let Some(name) = undef_dim {
        diags.push((E_WARNING, crate::exec::undefined_var_msg(&name)));
    }
    if let Err(e) = string_offset(dim, diags, unset) {
        return Step::Err(e);
    }
    let msg = if last {
        match wop {
            WOp::FetchRw => "Cannot increment/decrement string offsets",
            WOp::MakeRef | WOp::AssignRef(_) => "Cannot create references to/from string offsets",
            _ => "Cannot use assign-op operators with string offsets",
        }
    } else if matches!(segs[i + 1], RSeg::Here)
        && (HERE_REF.with(std::cell::Cell::get) || matches!(wop, WOp::MakeRef | WOp::AssignRef(_)))
    {
        // `ZEND_FETCH_LIST_W`, `ZEND_FETCH_DIM_REF`: an element taken by
        // reference.
        "Cannot create references to/from string offsets"
    } else if matches!(segs[i + 1], RSeg::Here) && HERE_INCDEC.with(std::cell::Cell::get) {
        // `ZEND_FETCH_DIM_INCDEC`: an element incremented or decremented.
        "Cannot increment/decrement string offsets"
    } else if matches!(segs[i + 1], RSeg::Prop(_))
        || (matches!(segs[i + 1], RSeg::Here) && HERE_OBJ.with(std::cell::Cell::get))
    {
        // FETCH_DIM_W/RW/UNSET feeding a property or dimension fetch.
        "Cannot use string offset as an object"
    } else {
        "Cannot use string offset as an array"
    };
    Step::Err(WalkErr::Error(msg.into()))
}

/// The string form of a value written to a string offset; its first byte
/// is stored (`zend_assign_to_string_offset`).
fn string_offset_value_bytes(val: &Value) -> Vec<u8> {
    match val.kind() {
        Kind::Str(v) => v.as_bytes().to_vec(),
        Kind::Int(i) => i.to_string().into_bytes(),
        Kind::Bool(true) => b"1".to_vec(),
        Kind::Bool(false) | Kind::Undef | Kind::Null => Vec::new(),
        Kind::Float(f) => php_runtime::float::format_double(*f, 17, false).into_bytes(),
        Kind::Array(_) => b"Array".to_vec(),
        Kind::Resource(r) => format!("Resource id #{}", r.handle()).into_bytes(),
        // Objects are converted by `__toString()` on the retry path
        // (`assign_string_offset` reports `StringOffsetObject`).
        Kind::Object(_) | Kind::Reference(_) => b"A".to_vec(),
    }
}

/// Writes one byte of a string (`zend_assign_to_string_offset`);
/// `undef_value` names the undefined variable the value was read from (its
/// warning comes after the offset checks).
fn assign_string_offset(
    s: &mut php_runtime::Slot,
    dim: &Value,
    val: &Value,
    diags: &mut Diags,
    undef_value: Option<&ZStr>,
) -> Result<Value, WalkErr> {
    let KindMut::Str(mut str) = s.kind_mut() else {
        return Ok(Value::Null);
    };
    let offset = string_offset(dim, diags, false)?;
    let len = i64::try_from(str.len()).unwrap_or(i64::MAX);
    if offset < -len {
        diags.push((E_WARNING, format!("Illegal string offset {offset}")));
        return Ok(Value::Null);
    }
    let offset = if offset < 0 { offset + len } else { offset };
    if let Some(name) = undef_value {
        diags.push((E_WARNING, crate::exec::undefined_var_msg(name)));
    }
    let bytes: Vec<u8> = match val.deref().into_owned() {
        Owned::Str(v) => v.as_bytes().to_vec(),
        Owned::Int(i) => i.to_string().into_bytes(),
        Owned::Bool(true) => b"1".to_vec(),
        Owned::Bool(false) | Owned::Undef | Owned::Null => Vec::new(),
        Owned::Float(f) => php_runtime::float::format_double(f, 17, false).into_bytes(),
        // `zval_try_get_string_func`.
        Owned::Array(_) => {
            diags.push((E_WARNING, "Array to string conversion".into()));
            b"Array".to_vec()
        }
        Owned::Resource(r) => format!("Resource id #{}", r.handle()).into_bytes(),
        Owned::Object(_) | Owned::Reference(_) => return Err(WalkErr::StringOffsetObject),
    };
    if bytes.is_empty() {
        std::hint::cold_path();
        return Err(WalkErr::Error(
            "Cannot assign an empty string to a string offset".into(),
        ));
    }
    if bytes.len() != 1 {
        diags.push((
            E_WARNING,
            "Only the first byte will be assigned to the string offset".into(),
        ));
    }
    let c = bytes[0];
    // In place when the variable holds the only handle
    // (`zend_assign_to_string_offset` separates a shared string only).
    str.set_byte(usize::try_from(offset).unwrap_or(0), c);
    Ok(Value::Str(ZStr::from_byte(c)))
}

/// The walk inside one container.
#[allow(clippy::too_many_lines)]
pub(crate) fn descend(
    v: &mut php_runtime::Slot,
    segs: &[RSeg],
    i: usize,
    wop: &mut WOp,
    diags: &mut Diags,
    undef: bool,
) -> Step {
    if i == segs.len() {
        return apply_final(v, wop);
    }
    if matches!(segs[i], RSeg::Here) {
        return Step::Done(Value::indirect(std::ptr::from_mut(v).cast::<Value>()));
    }
    if let Some(r) = v.as_php_ref() {
        // Walked through the container's own handle: a temporary clone
        // released afterwards would be buffered as a GC possible root
        // (php-src never touches the count here).
        let r: &PhpRef = r;
        if r.try_borrow().is_none() {
            return Step::Err(WalkErr::Error(
                "Cannot modify a value while it is being iterated".into(),
            ));
        }
        let dim = !matches!(segs[i], RSeg::Prop(_));
        let last = i + 1 == segs.len();
        // `ZEND_ASSIGN_DIM_OP` works on the referenced value unchecked; the
        // fetches and `ZEND_ASSIGN_DIM` verify a typed reference first.
        if dim && !matches!(wop, WOp::Unset) && !(last && matches!(wop, WOp::AssignOp(..))) {
            if let Some(msg) = crate::typed_refs::walk_auto_init_error(r) {
                return Step::Err(WalkErr::TypeError(msg));
            }
        }
        let mut b = r.borrow_mut();
        // A fetch (`zend_fetch_dimension_address`: FETCH_DIM_W, _RW and
        // _UNSET) makes an array of a referenced `false` without the
        // false-to-array deprecation, which only `ZEND_ASSIGN_DIM`,
        // `ZEND_ASSIGN_DIM_OP` and `ZEND_UNSET_DIM` raise.
        let fetch = !last || matches!(wop, WOp::FetchRw | WOp::MakeRef | WOp::AssignRef(_));
        if dim && fetch && matches!(b.kind(), Kind::Bool(false)) {
            if matches!(wop, WOp::Unset) {
                return Step::Done(Value::Null);
            }
            *b = Value::Array(ZArray::new());
        }
        return descend(
            php_runtime::Slot::from_mut(&mut b),
            segs,
            i,
            wop,
            diags,
            false,
        );
    }
    if let Some(step) = held_string_step(v, i) {
        return step;
    }
    let last = i + 1 == segs.len();
    let is_unset = matches!(wop, WOp::Unset);
    match &segs[i] {
        // (Stopped at above.)
        RSeg::Here => Step::Done(Value::Null),
        RSeg::Prop(name) => {
            if let Some(o) = v.as_object() {
                Step::Obj(o.clone(), i)
            } else {
                if is_unset {
                    return Step::Done(Value::Null);
                }
                let tn = v.value_name();
                let tn = if undef { "null".to_string() } else { tn };
                // `zend_throw_non_object_error`: ASSIGN_OBJ and
                // ASSIGN_OBJ_OP "assign", PRE/POST_INC/DEC_OBJ
                // "increment/decrement", FETCH_OBJ_W/RW "modify".
                if last
                    && matches!(
                        wop,
                        WOp::Assign(_) | WOp::AssignOp(..) | WOp::AssignDeref(_)
                    )
                {
                    // ZEND_ASSIGN_OBJ reads OP_DATA before it looks at the
                    // object.
                    if matches!(&wop, WOp::Assign(v) if v.is_null()) {
                        push_pending_value(segs, diags);
                    }
                    Step::Err(WalkErr::Error(format!(
                        "Attempt to assign property \"{}\" on {tn}",
                        name.to_string_lossy()
                    )))
                } else if last && matches!(wop, WOp::FetchRw) {
                    // A final FetchRw walk is the read of `++`/`--`
                    // (compound assignments walk with `WOp::AssignOp`).
                    Step::Err(WalkErr::Error(format!(
                        "Attempt to increment/decrement property \"{}\" on {tn}",
                        name.to_string_lossy()
                    )))
                } else {
                    Step::Err(WalkErr::Error(format!(
                        "Attempt to modify property \"{}\" on {tn}",
                        name.to_string_lossy()
                    )))
                }
            }
        }
        seg @ (RSeg::Dim(_) | RSeg::Append) => {
            match v.kind() {
                Kind::Array(_) => {}
                Kind::Undef | Kind::Null => {
                    if is_unset {
                        return Step::Done(Value::Null);
                    }
                    v.set(Value::Array(ZArray::new()));
                }
                Kind::Bool(&false) => {
                    if is_unset {
                        // UNSET_DIM / FETCH_DIM_UNSET leave `false` alone.
                        diags.push((E_DEPRECATED, FALSE_TO_ARRAY.into()));
                        return Step::Done(Value::Null);
                    }
                    v.set(Value::Array(ZArray::new()));
                    if let Some(step) = false_to_array_site(v, i, diags) {
                        return step;
                    }
                }
                Kind::Object(o) => return Step::Obj(o.clone(), i),
                Kind::Str(_) => return string_container_step(v, segs, i, wop, diags),
                _ => {
                    if is_unset {
                        return Step::Err(WalkErr::Error(
                            "Cannot unset offset in a non-array variable".into(),
                        ));
                    }
                    // `ZEND_ASSIGN_DIM_OP` reads the offset before
                    // `zend_binary_assign_op_dim_slow` throws; the fetches
                    // and `ZEND_ASSIGN_DIM` throw first.
                    if last
                        && matches!(wop, WOp::AssignOp(..))
                        && matches!(&seg, RSeg::Dim(v) if v.is_null())
                    {
                        if let Some(name) = take_pending(segs, i) {
                            diags.push((E_WARNING, crate::exec::undefined_var_msg(&name)));
                        }
                    }
                    return Step::Err(WalkErr::Error(
                        "Cannot use a scalar value as an array".into(),
                    ));
                }
            }
            let KindMut::Array(mut arr) = v.kind_mut() else {
                return Step::Done(Value::Null);
            };
            match seg {
                RSeg::Append => {
                    let t = arr.make_mut();
                    if last {
                        match wop {
                            WOp::Assign(val) => {
                                // ZEND_ASSIGN_DIM reads OP_DATA before the
                                // insertion.
                                if val.is_null() {
                                    push_pending_value(segs, diags);
                                }
                                let val = std::mem::take(val);
                                if t.push(val.clone()).is_err() {
                                    return Step::Err(WalkErr::Error(
                                        "Cannot add element to the array as the next element is already occupied".into(),
                                    ));
                                }
                                Step::Done(val)
                            }
                            WOp::AssignRef(r) => {
                                let r = std::mem::take(r);
                                if t.push(r.clone()).is_err() {
                                    return Step::Err(WalkErr::Error(
                                        "Cannot add element to the array as the next element is already occupied".into(),
                                    ));
                                }
                                Step::Done(r)
                            }
                            _ => {
                                // ZEND_ASSIGN_DIM_OP reads OP_DATA once it
                                // has the new element.
                                if matches!(wop, WOp::AssignOp(..)) && reads_pending() {
                                    push_pending_value(segs, diags);
                                }
                                // The key `push_mut` uses (`nNextFreeElement`).
                                let slot_key = t.next_index();
                                match t.push_mut(Value::Null) {
                                    Ok(slot) => {
                                        if matches!(wop, WOp::AssignOp(..)) {
                                            record_append(i, slot_key);
                                        }
                                        apply_final(slot, wop)
                                    }
                                    Err(_) => Step::Err(WalkErr::Error(
                                        "Cannot add element to the array as the next element is already occupied".into(),
                                    )),
                                }
                            }
                        }
                    } else {
                        let slot_key = t.next_index();
                        match t.push_mut(Value::Null) {
                            Ok(slot) => {
                                if matches!(wop, WOp::AssignOp(..)) {
                                    record_append(i, slot_key);
                                }
                                descend(slot, segs, i + 1, wop, diags, true)
                            }
                            Err(_) => {
                                Step::Err(WalkErr::Error(
                                        "Cannot add element to the array as the next element is already occupied".into(),
                                    ))
                            }
                        }
                    }
                }
                RSeg::Dim(k) => {
                    let key = match k.kind() {
                        Kind::Int(n) => ArrayKey::Int(*n),
                        Kind::Str(s) => ArrayKey::from_zstr(s),
                        _ => {
                            // `SEPARATE_ARRAY` comes before the key is
                            // looked at, here and below. (Not after a stop:
                            // that holds the table, to see it freed.)
                            arr.make_mut();
                            match slow_key(&mut arr, k, segs, i, is_unset, diags) {
                                Ok(key) => key,
                                Err(step) => return step,
                            }
                        }
                    };
                    if is_unset {
                        if last {
                            if arr.contains_key(&key) {
                                // `zval_ptr_dtor` of the removed element:
                                // a possible root when it stays referenced.
                                // (Released once the walk is over, see
                                // `apply_final`.)
                                if let Some(old) = arr.make_mut().remove(&key) {
                                    crate::gc::possible_root(&old);
                                    *wop = WOp::Assign(old);
                                }
                            } else {
                                arr.make_mut();
                            }
                            return Step::Done(Value::Null);
                        }
                        if !arr.contains_key(&key) {
                            arr.make_mut();
                            return Step::Done(Value::Null);
                        }
                        let t = arr.make_mut();
                        let Some(slot) = t.get_mut(&key) else {
                            return Step::Done(Value::Null);
                        };
                        return descend(slot, segs, i + 1, wop, diags, false);
                    }
                    let t = arr.make_mut();
                    let rw = matches!(wop, WOp::FetchRw | WOp::AssignOp(..));
                    // A read-modify-write warns about a missing key before
                    // adding it (`zend_undefined_index_write`).
                    let found = if rw { t.position_of(&key) } else { None };
                    if rw && found.is_none() {
                        match site(i, PH_UNDEF_KEY) {
                            Site::Defer => diags.push((E_WARNING, undefined_key_msg(&key))),
                            Site::Skip => {}
                            // `EG(exception)`: the key is not added.
                            Site::Suppressed => return Step::Done(Value::Null),
                            Site::Pause => return undefined_key_pause(&mut arr, &key, i),
                        }
                    }
                    let (slot, existed) = if let Some(pos) = found {
                        match t.at_mut(pos) {
                            Some(slot) => (slot, true),
                            None => return Step::Done(Value::Null),
                        }
                    } else {
                        let (slot, inserted) = t.lookup_ex(key.clone());
                        (slot, !inserted)
                    };
                    if last {
                        if matches!(wop, WOp::AssignRef(_)) {
                            apply_final(slot, wop)
                        } else {
                            if matches!(&wop, WOp::Assign(v) if v.is_null()) && reads_pending() {
                                return value_site(&mut arr, segs, i, &key, wop, diags);
                            }
                            // ZEND_ASSIGN_DIM_OP reads OP_DATA once it
                            // has the slot.
                            if matches!(wop, WOp::AssignOp(..)) && reads_pending() {
                                push_pending_value(segs, diags);
                            }
                            if rw && existed && diags.is_empty() {
                                if let Some(step) = concat_in_place(slot, segs, wop) {
                                    return step;
                                }
                            }
                            let step = apply_final(slot, wop);
                            if !existed && rw {
                                watch_rw_container(&arr);
                            }
                            step
                        }
                    } else {
                        descend(slot, segs, i + 1, wop, diags, !existed)
                    }
                }
                RSeg::Prop(_) | RSeg::Here => Step::Done(Value::Null),
            }
        }
    }
}

/// The deprecation of a `false` container just made the (new, empty)
/// array `v` (`zend_false_to_array_deprecated`, raised with the array
/// held). `Some` stops the walk with that step.
#[cold]
#[inline(never)]
fn false_to_array_site(v: &mut php_runtime::Slot, i: usize, diags: &mut Diags) -> Option<Step> {
    match site(i, PH_FALSE) {
        Site::Defer => {
            diags.push((E_DEPRECATED, FALSE_TO_ARRAY.into()));
            None
        }
        Site::Skip | Site::Suppressed => None,
        Site::Pause => {
            let KindMut::Array(mut a) = v.kind_mut() else {
                return None;
            };
            // Its own table (not the shared empty one), whose count then
            // tells whether the error handler freed it.
            a.make_mut();
            Some(pause(
                i,
                PH_FALSE,
                E_DEPRECATED,
                FALSE_TO_ARRAY.into(),
                a.clone(),
                Check::False,
            ))
        }
    }
}

/// The key of an offset `k` of segment `i` that is neither an int nor a
/// string, in the array `arr` (`slow_index_convert_w`): an undefined
/// variable is read first (its warning), then the offset converts (null,
/// float and resource diagnostics), each raised as the walk's mode says
/// with the separated array held. `Err` ends the walk with that step.
#[cold]
#[inline(never)]
fn slow_key(
    arr: &mut ZArray,
    k: &Value,
    segs: &[RSeg],
    i: usize,
    is_unset: bool,
    diags: &mut Diags,
) -> Result<ArrayKey, Step> {
    let last = i + 1 == segs.len();
    // ZEND_UNSET_DIM maps a null offset to "" without the null-offset
    // deprecation; intermediate unset fetches (FETCH_DIM_UNSET) still
    // raise it.
    if is_unset && last && k.is_null() {
        return Ok(ArrayKey::Str(ZStr::empty()));
    }
    if k.is_null() {
        if let Some(step) = undefined_offset_site(arr, segs, i, diags) {
            std::hint::cold_path();
            return Err(step);
        }
    }
    // Only the final ZEND_UNSET_DIM reports "Cannot unset offset";
    // FETCH_DIM_UNSET converts like a write fetch.
    let ctx = if is_unset && last {
        KeyCtx::Unset
    } else {
        KeyCtx::Write
    };
    let n = diags.len();
    let key = key_of(k, diags, ctx).map_err(Step::Err)?;
    if diags.len() > n {
        if let Some(step) = key_site(arr, i, diags, n) {
            std::hint::cold_path();
            return Err(step);
        }
    }
    Ok(key)
}

/// The "Undefined variable" warning of an offset of segment `i` read from
/// an undefined compiled variable (`slow_index_convert_w`'s `IS_UNDEF`);
/// nothing for a null offset of another origin. `Some` stops the walk.
#[cold]
fn undefined_offset_site(
    arr: &mut ZArray,
    segs: &[RSeg],
    i: usize,
    diags: &mut Diags,
) -> Option<Step> {
    let s = site(i, PH_UNDEF);
    if matches!(s, Site::Skip) {
        return None;
    }
    let name = take_pending(segs, i)?;
    let msg = crate::exec::undefined_var_msg(&name);
    match s {
        Site::Pause => {
            arr.make_mut();
            Some(pause(
                i,
                PH_UNDEF,
                E_WARNING,
                msg,
                arr.clone(),
                Check::Index,
            ))
        }
        // `EG(exception)`: the fetch gives up.
        Site::Suppressed => Some(Step::Done(Value::Null)),
        Site::Defer | Site::Skip => {
            diags.push((E_WARNING, msg));
            None
        }
    }
}

/// The diagnostic `key_of` raised converting an offset of segment `i` (the
/// entries of `diags` from `n` on). `Some` stops the walk.
#[cold]
fn key_site(arr: &mut ZArray, i: usize, diags: &mut Diags, n: usize) -> Option<Step> {
    match site(i, PH_KEY) {
        Site::Defer => None,
        Site::Skip => {
            diags.truncate(n);
            None
        }
        Site::Suppressed => {
            diags.truncate(n);
            Some(Step::Done(Value::Null))
        }
        Site::Pause => {
            let (level, msg) = diags.drain(n..).next()?;
            arr.make_mut();
            Some(pause(i, PH_KEY, level, msg, arr.clone(), Check::Index))
        }
    }
}

/// The live walk's stop at the "Undefined array key" warning of a
/// read-modify-write whose key is missing from `arr`
/// (`zend_undefined_index_write` / `zend_undefined_offset_write`: raised
/// before the key is added, with the array held).
#[cold]
#[inline(never)]
fn undefined_key_pause(arr: &mut ZArray, key: &ArrayKey, i: usize) -> Step {
    arr.make_mut();
    pause(
        i,
        PH_UNDEF_KEY,
        E_WARNING,
        undefined_key_msg(key),
        arr.clone(),
        Check::Index,
    )
}

/// The final assignment at `key` of the array `arr` (segment `i`) when the
/// value may be an undefined variable pending for the walk: `ZEND_ASSIGN_DIM`
/// reads `OP_DATA` once it has the slot, so its warning comes after the
/// offsets' diagnostics; then the store.
#[cold]
#[inline(never)]
fn value_site(
    arr: &mut ZArray,
    segs: &[RSeg],
    i: usize,
    key: &ArrayKey,
    wop: &mut WOp,
    diags: &mut Diags,
) -> Step {
    if let Some(name) = take_pending(segs, VALUE) {
        let msg = crate::exec::undefined_var_msg(&name);
        match site(i, PH_VALUE) {
            Site::Defer => diags.push((E_WARNING, msg)),
            Site::Pause => {
                arr.make_mut();
                return pause(i, PH_VALUE, E_WARNING, msg, arr.clone(), Check::Value);
            }
            Site::Skip | Site::Suppressed => {}
        }
    }
    let slot = arr.make_mut().lookup(key.clone());
    apply_final(slot, wop)
}

/// Collects the warning of the undefined variable pending as the assigned
/// value of the walk over `segs`, if any.
#[cold]
fn push_pending_value(segs: &[RSeg], diags: &mut Diags) {
    if let Some(name) = take_pending(segs, VALUE) {
        diags.push((E_WARNING, crate::exec::undefined_var_msg(&name)));
    }
}

/// php-src once an error handler threw at the diagnostic of phase `phase`
/// of segment `seg`'s fetch, which goes on with `EG(exception)` set:
/// converting a `false` container has no exception check, so that fetch
/// completes (an intermediate `FETCH_DIM_W` adds its key, `FETCH_DIM_RW`
/// gives up at a missing one; a final assignment stores its value, as it
/// also does after the value's own warning) and raises nothing more; the
/// opcodes after it do not run.
#[cold]
#[inline(never)]
fn unwind_live(
    segs: &[RSeg],
    wop: &mut WOp,
    walk: &mut dyn FnMut(&[RSeg], &mut WOp, &mut Diags) -> Step,
    seg: usize,
    phase: u8,
) {
    let mode = Mode::Unwind { seg, phase };
    let mut diags = Vec::new();
    let substitute = if seg + 1 < segs.len() {
        Some(if matches!(wop, WOp::FetchRw | WOp::AssignOp(..)) {
            WOp::FetchRw
        } else {
            WOp::Assign(Value::Null)
        })
    } else if matches!(wop, WOp::MakeRef | WOp::AssignRef(_)) {
        // The final `FETCH_DIM_W`: the reference is never made.
        Some(WOp::Assign(Value::Null))
    } else {
        None
    };
    let s = match substitute {
        // The walk ends at the interrupted fetch.
        Some(mut w) => with_mode(mode, || walk(&segs[..=seg], &mut w, &mut diags)),
        None => with_mode(mode, || walk(segs, wop, &mut diags)),
    };
    // (A typed reference would need the VM.)
    if let Step::RefAssign(r, v) = s {
        if !crate::typed_refs::has_type_sources(&r) {
            r.set(v);
        }
        crate::gc::release_duplicate(Value::Reference(r));
    }
}

thread_local! {
    /// The elements `[]` segments appended during the first walk of a
    /// compound assignment, as (segment index, key). `ZEND_ASSIGN_DIM_OP`
    /// with no offset inserts one null element and operates on it in place
    /// (`zend_hash_next_index_insert(ht, &EG(uninitialized_zval))`); the
    /// silent write-back walk targets those elements instead of appending
    /// again (bug32833: `$a[] .= 'x'`).
    static APPENDED: std::cell::RefCell<Vec<(usize, i64)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// See `APPENDED`.
#[cold]
#[inline(never)]
fn record_append(seg: usize, key: i64) {
    APPENDED.with(|a| a.borrow_mut().push((seg, key)));
}

/// The segments for the write-back walk of a compound assignment whose
/// first walk over `segs` appended elements: each recorded `[]` becomes
/// the offset of the element it appended. `None` when nothing was
/// appended (the walk is repeated over `segs` as is).
fn take_appended_segs(segs: &[RSeg]) -> Option<Vec<RSeg>> {
    if !segs.iter().any(|s| matches!(s, RSeg::Append)) {
        std::hint::cold_path();
        return None;
    }
    let rec = APPENDED.with(|a| std::mem::take(&mut *a.borrow_mut()));
    if rec.is_empty() {
        std::hint::cold_path();
        return None;
    }
    let mut out = segs.to_vec();
    for (i, k) in rec {
        if let Some(seg @ RSeg::Append) = out.get_mut(i) {
            *seg = RSeg::Dim(Value::Int(k));
        }
    }
    Some(out)
}

thread_local! {
    /// The `ArrayAccess` object and offset a read-modify-write walk ended
    /// on (`FETCH_DIM_RW` on an object yields a temporary): set by
    /// `Vm::obj_walk`, taken by `Vm::fetch_rw`.
    static OVERLOADED_RW: std::cell::Cell<Option<(Obj, Value)>> =
        const { std::cell::Cell::new(None) };
    /// The array whose missing key a read-modify-write walk added, held
    /// across the "Undefined array key" warning like
    /// `zend_undefined_index_write`'s `GC_ADDREF`: an error handler that
    /// writes to or frees the array leaves this the only owner.
    static RW_UNDEF_WATCH: std::cell::Cell<Option<ZArray>> = const { std::cell::Cell::new(None) };
    /// Set when a `WOp::FetchRw` walk was abandoned that way, or given up
    /// when a live walk's error handler freed or shared the array (read by
    /// `Vm::fetch_rw`).
    static RW_SKIPPED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The frame depth of a `$o->p =& f()` walk whose value is not a
    /// reference: set by `Vm::place_assign_ref_nonvar_prop`, taken by
    /// `Vm::assign_property_ref` once the walk reaches the property.
    static PENDING_NONVAR_REF: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
    /// A `ZEND_FETCH_DIM_W`/`_RW` on C's ops marked `ZEND_FETCH_DIM_OBJ`
    /// (its element then a property's container): a string offset there is
    /// "used as an object".
    static HERE_OBJ: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// A `ZEND_FETCH_LIST_W` on C's ops (its element then made a
    /// reference): a string offset there is "Cannot create references
    /// to/from string offsets".
    static HERE_REF: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// A `ZEND_FETCH_DIM_RW` on C's ops marked `ZEND_FETCH_DIM_INCDEC` (its
    /// element then incremented or decremented): a string offset there is
    /// "Cannot increment/decrement string offsets".
    static HERE_INCDEC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The exception an error handler threw at the "Undefined property"
    /// warning (or the dynamic-property deprecation) of `$o->undef++`:
    /// `zend_std_get_property_ptr_ptr` has added the null property by then
    /// and the increment still happens; `ZEND_PRE_INC_OBJ` and the other
    /// `++`/`--` of a property throw it after writing the result
    /// ([`take_rw_throw`]; see `Vm::rw_dynamic_threw`). With it, the
    /// exception pending before (`Vm::eg_exception_pending`, which holds
    /// this one meanwhile).
    static RW_THROW: std::cell::Cell<Option<(Throw, Option<Obj>)>> =
        const { std::cell::Cell::new(None) };
    /// The frame depth of the silent write-back walk of `++`/`--` (after
    /// `FETCH_DIM_RW` has reported the offsets): the container walks it
    /// reaches through objects drop their diagnostics too.
    static QUIET_AT: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// The exception an error handler threw at the warning of a missing
/// property's `++`/`--` (`RW_THROW`), taken: the opcode throws it once it
/// has written the property and its result (`EG(exception)` was set all
/// along in php-src), and it is no longer pending.
pub(crate) fn take_rw_throw(vm: &mut Vm) -> Option<Throw> {
    let (t, before) = RW_THROW.with(std::cell::Cell::take)?;
    vm.eg_exception_pending = before;
    Some(t)
}

impl Vm {
    /// An error handler threw `t` while `read_property` made the place it
    /// answers with ([`crate::ext::PropCtx::Compound`]): the operation goes on
    /// there with the exception pending, which the opcode throws after it, as
    /// php-src does with `EG(exception)` set. Anything but an exception is
    /// given back.
    pub fn hold_exception_of_place(&mut self, t: Throw) -> VmResult<()> {
        let Throw::Exception(e) = &t else {
            return Err(t);
        };
        let before = self.eg_exception_pending.replace(e.clone());
        RW_THROW.with(|c| c.set(Some((t, before))));
        Ok(())
    }

    /// `$o->name op= rhs` in the place `r` a native class answered with.
    #[cold]
    #[inline(never)]
    fn assign_op_native_place(&mut self, op: BinaryOp, r: &PhpRef, rhs: &Value) -> VmResult<Value> {
        let cur = r.get();
        let done = self.assign_op_value(op, &cur, rhs).and_then(|nv| {
            cur.release();
            self.assign_ref(r, nv)
        });
        match take_rw_throw(self) {
            Some(t) => Err(self.assign_op_after_failed_read(t, done)),
            None => done,
        }
    }
}

/// Runs `f` (a walk binding a property by reference) marked as the
/// `ZEND_RETURNS_FUNCTION` case whose value is no reference (see
/// [`take_nonvar_ref`]): the property is fetched first, then the notice.
pub(crate) fn with_nonvar_ref<R>(depth: usize, f: impl FnOnce() -> R) -> R {
    let saved = PENDING_NONVAR_REF.with(|c| c.replace(Some(depth)));
    let r = f();
    PENDING_NONVAR_REF.with(|c| c.set(saved));
    r
}

/// Whether the property reference assignment at frame depth `depth` is the
/// `ZEND_RETURNS_FUNCTION` case of [`Vm::place_assign_ref`] (a call result
/// that is not a reference); clears the mark.
pub(crate) fn take_nonvar_ref(depth: usize) -> bool {
    PENDING_NONVAR_REF.with(|c| {
        if c.get() == Some(depth) {
            c.set(None);
            true
        } else {
            false
        }
    })
}

/// See `RW_UNDEF_WATCH`.
#[cold]
fn watch_rw_container(arr: &ZArray) {
    RW_UNDEF_WATCH.with(|w| w.set(Some(arr.clone())));
}

/// After a read-modify-write walk's diagnostics: whether the error handler
/// wrote to or freed the array whose missing key the walk added
/// (`zend_undefined_index_write` / `zend_undefined_offset_write` then
/// return NULL and the operation is skipped; bug70662, bug78598).
fn rw_container_changed(wop: &WOp) -> bool {
    if !matches!(wop, WOp::FetchRw | WOp::AssignOp(..)) {
        return false;
    }
    let changed = RW_UNDEF_WATCH
        .with(std::cell::Cell::take)
        .is_some_and(|a| a.refcount() == 1);
    if changed && matches!(wop, WOp::FetchRw) {
        RW_SKIPPED.with(|c| c.set(true));
    }
    changed
}

/// Whether `a op b` may run PHP code (a warning's handler, a `__toString()`):
/// not for two ints, nor for arithmetic on numbers.
pub(crate) fn operation_runs_code(op: BinaryOp, a: &Value, b: &Value) -> bool {
    use php_runtime::tymask::{DOUBLE, LONG};
    // (A float an int is made of may lose precision, which is reported.)
    let numbers = match op {
        BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Pow => {
            LONG | DOUBLE
        }
        _ => LONG,
    };
    !(a.ty_in(numbers) && b.ty_in(numbers) || op == BinaryOp::Add && a.is_array() && b.is_array())
}

/// Whether `op` on `cur` is the `.=` php-src's typed paths make on the
/// string in place (`zend_binary_assign_op_typed_prop()` /
/// `_typed_ref()`: `concat_function(zptr, zptr, value)`), which a failure
/// leaves as it was, rather than into a temporary that is checked.
pub(crate) fn concats_in_place(op: BinaryOp, cur: &Value) -> bool {
    op == BinaryOp::Concat && cur.ty_in(php_runtime::tymask::STRING)
}

///
/// The value replaced goes into `wop`, whose owner drops it after the walk:
/// it may hold the last reference to the containers the walk still has open
/// (`$c['k'][1] = 4` where `$c['k'][1]` is `&$c`). php-src likewise releases
/// it (`garbage`) last.
pub(crate) fn apply_final(v: &mut php_runtime::Slot, wop: &mut WOp) -> Step {
    match wop {
        WOp::Assign(held) => {
            let val = std::mem::take(held);
            if let Some(r) = v.as_php_ref() {
                return Step::RefAssign(r.clone(), val);
            }
            // `zval_ptr_dtor` of the value replaced (an element, a static
            // property): a possible root when it stays referenced, as when
            // a variable holding it is overwritten.
            *held = v.replace(val.clone());
            crate::gc::possible_root(held);
            Step::Done(val)
        }
        WOp::FetchRw | WOp::AssignOp(..) => Step::Done(v.deref()),
        WOp::MakeRef => Step::Done(Value::Reference(v.make_ref())),
        WOp::AssignRef(held) => {
            let r = std::mem::take(held);
            *held = v.replace(r.clone());
            crate::gc::possible_root(held);
            Step::Done(r)
        }
        WOp::Unset => {
            let old = v.take();
            crate::gc::possible_root(&old);
            *wop = WOp::Assign(old);
            Step::Done(Value::Null)
        }
        WOp::AssignDeref(d) => {
            if let Some(r) = v.as_php_ref() {
                d.hit = DeferredHit::Ref(r.clone());
            } else if d.own {
                d.old = v.take();
                d.hit = DeferredHit::Slot;
            } else {
                // Read now, after the container was fetched for writing.
                let val = d.src.get();
                d.old = v.replace(val.clone());
                crate::gc::possible_root(&d.old);
                return Step::Done(val);
            }
            Step::Done(Value::Null)
        }
    }
}

/// `$a += $b` of two arrays where `$a` is a variable, an element or a
/// property without a type (`add_function_array` with `result == op1`): the
/// array in `slot`, or in the reference without a type it holds, is added to
/// instead of copied. `None`, with nothing done, for anything else.
///
/// `rhs` is a handle the caller took before it borrowed `slot`, not `$b`
/// itself: that may be a reference to the array in `slot` or to one `slot`
/// lies in. The handle makes such an array a shared one, which nothing here
/// writes to.
#[inline(never)]
pub(crate) fn union_in_place(slot: &mut php_runtime::Slot, rhs: &ZArray) -> Option<Value> {
    fn add(to: &mut ZArray, rhs: &ZArray) -> Value {
        ops::array_union_assign(to, rhs);
        Value::Array(to.clone())
    }
    match slot.kind_mut() {
        KindMut::Array(mut a) => Some(add(&mut a, rhs)),
        // (Read where it is: another handle would note a possible root when
        // it goes.)
        KindMut::Reference(r) if r.meta().is_none() => {
            let mut inner = r.try_borrow_mut()?;
            let sum = match inner.kind_mut() {
                KindMut::Array(mut a) => Some(add(&mut a, rhs)),
                _ => None,
            };
            sum
        }
        _ => None,
    }
}

/// `.=` on a slot holding a string, in place. php-src's `ZEND_ASSIGN_DIM_OP`
/// and `ZEND_ASSIGN_STATIC_PROP_OP` operate on the fetched slot
/// (`zend_binary_op(var_ptr, var_ptr, value)`: `concat_function` with
/// `result == op1` extends the string with `zend_string_extend` when
/// nothing else holds it; a shared or interned string is copied once and
/// grows in place from then on), where the generic walk yields a copy of
/// the value, concatenates into a new string of the full length and writes
/// that back with a second, silent walk. `None` leaves the operation to
/// that walk: a right-hand side that is neither a string nor an int (its
/// conversion may warn or call `__toString()`), a slot not holding a
/// string directly (a reference, another type), or a `[]` segment in
/// `segs` (its appended element is recorded for the write-back walk).
/// Callers use it only while no diagnostic of the walk is pending: an
/// error handler raised afterwards could otherwise observe or abort an
/// operation that has already happened. The operation becomes
/// [`WOp::FetchRw`], whose finished step is the result, so the callers'
/// write-back of a compound assignment is skipped.
///
/// An array `+=` an array is added to in place likewise
/// ([`union_in_place`]).
fn concat_in_place(slot: &mut php_runtime::Slot, segs: &[RSeg], wop: &mut WOp) -> Option<Step> {
    let WOp::AssignOp(BinaryOp::Concat, rhs) = wop else {
        std::hint::cold_path();
        if let WOp::AssignOp(BinaryOp::Add, rhs) = wop {
            let result = union_in_place(slot, rhs.as_array()?)?;
            *wop = WOp::FetchRw;
            return Some(Step::Done(result));
        }
        return None;
    };
    if segs.iter().any(|seg| matches!(seg, RSeg::Append)) {
        std::hint::cold_path();
        return None;
    }
    let KindMut::Str(mut s) = slot.kind_mut() else {
        std::hint::cold_path();
        return None;
    };
    match rhs.kind_mut() {
        KindMut::Str(add) => s.append_str(&add),
        KindMut::Int(i) => s.append_long(*i),
        _ => {
            std::hint::cold_path();
            return None;
        }
    }
    let result = Value::Str(s.clone());
    *wop = WOp::FetchRw;
    Some(Step::Done(result))
}

/// Completes a [`DeferredHit::Slot`]: stores a handle to `src`'s array in
/// its element `seg`, the final slot: `$t = &$a; $a[] = $t;` makes `$a`
/// contain itself, like php-src. Returns the assigned value.
fn store_self_reference(seg: &RSeg, src: &PhpRef) -> Option<Value> {
    let key = match seg {
        // The table's last element.
        RSeg::Append => None,
        RSeg::Dim(k) => Some(key_of(k, &mut Vec::new(), KeyCtx::Write).ok()?),
        RSeg::Prop(_) | RSeg::Here => return None,
    };
    let mut b = src.borrow_mut();
    let stored = match b.kind_mut() {
        KindMut::Array(mut a) => {
            let stored = a.store_self_at(&[key]).map(|()| Value::Array(a.clone()));
            if stored.is_some() {
                // The collector tracks arrays that contain themselves, so
                // the cycle is freed like php-src's array roots.
                crate::gc::self_array_created(&a);
            }
            stored
        }
        _ => None,
    };
    drop(b);
    stored
}

/// How a read-modify-write of a missing dynamic property goes on when the
/// error handler throws at its warning (see [`Vm::rw_dynamic_threw`]).
#[derive(Clone, Copy)]
enum RwThrow<'a> {
    /// `++`/`--`.
    IncDec,
    /// A compound assignment with this operator and right-hand side.
    Op(BinaryOp, &'a Value),
}

impl Vm {
    /// Drops the handles that compiled variables keep on slot `idx` of
    /// Emits deferred diagnostics.
    #[inline(always)]
    pub(crate) fn flush_diags(&mut self, diags: Diags) -> VmResult<()> {
        if php_runtime::hint::unexpected(!diags.is_empty()) {
            self.flush_diags_slow(diags)?;
        }
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn flush_diags_slow(&mut self, diags: Diags) -> VmResult<()> {
        for (level, msg) in diags {
            self.error(level, &msg)?;
        }
        Ok(())
    }

    pub(crate) fn walk_err(&mut self, e: WalkErr) -> Throw {
        match e {
            WalkErr::Error(m) => self.make_throw("Error", &m),
            WalkErr::TypeError(m) => self.make_throw("TypeError", &m),
            // Only reached when no caller could convert the value.
            WalkErr::StringOffsetObject => {
                self.make_throw("Error", "Cannot assign an object to a string offset")
            }
        }
    }

    /// The rest of `zend_assign_to_string_offset` for an object value, once
    /// the walk has checked the offset ([`WalkErr::StringOffsetObject`]):
    /// converts it (`__toString()` may throw, leaving the string as it
    /// was), warns when more than one byte results, and writes the first
    /// byte by walking the place again (`rewalk`) with the converted value.
    #[cold]
    #[inline(never)]
    fn assign_string_offset_object(
        &mut self,
        wop: &WOp,
        rewalk: impl FnOnce(&mut Self, WOp) -> VmResult<Value>,
    ) -> VmResult<Value> {
        let WOp::Assign(val) = wop else {
            std::hint::cold_path();
            return Err(self.walk_err(WalkErr::StringOffsetObject));
        };
        let s = self.to_zstr(&val.deref())?;
        let first = match s.as_bytes() {
            [] => ZStr::empty(),
            [c] => ZStr::from_byte(*c),
            [c, ..] => {
                let c = *c;
                self.warning("Only the first byte will be assigned to the string offset")?;
                ZStr::from_byte(c)
            }
        };
        rewalk(self, WOp::Assign(Value::Str(first)))
    }

    /// `quiet` drops the walk's deferred diagnostics: the write-back walk
    /// of a compound assignment repeats offset conversions the first walk
    /// already reported. Otherwise, with an error handler set, the base
    /// container's walk runs live ([`Vm::run_live`]).
    #[allow(clippy::too_many_lines)]
    fn write_place_inner(
        &mut self,
        base: RBase,
        segs: &[RSeg],
        mut wop: WOp,
        quiet: bool,
    ) -> VmResult<Value> {
        let again = (matches!(
            wop,
            WOp::AssignOp(..) | WOp::FetchRw
        ) || matches!(&wop, WOp::Assign(v) if v.ty_in(php_runtime::tymask::OBJECT | php_runtime::tymask::REFERENCE)))
        .then(|| base.clone());
        let live = !quiet && self.live_walk(segs, &wop);
        let mut diags = Vec::new();
        let step = match base {
            RBase::Cell(cell) => {
                if let Some(v) = self.typed_static_write(&cell, segs, &mut wop)? {
                    return Ok(v);
                }
                // An uninitialized typed property that is written to or
                // made a reference (`zend_handle_fetch_obj_flags`); it stays
                // one where it is used as an object, which fails.
                if !matches!(segs.first(), Some(RSeg::Prop(_))) && !matches!(wop, WOp::Unset) {
                    let mut b = cell.borrow_mut();
                    if b.is_undef() {
                        *b = Value::Null;
                    }
                }
                if segs.is_empty() {
                    let mut b = cell.borrow_mut();
                    // `ZEND_ASSIGN_STATIC_PROP_OP` with `.=` on a string
                    // extends it in place (`typed_static_write` has let a
                    // typed property holding a string through).
                    let s = match concat_in_place(
                        php_runtime::Slot::from_mut(&mut b),
                        segs,
                        &mut wop,
                    ) {
                        Some(s) => s,
                        None => apply_final(php_runtime::Slot::from_mut(&mut b), &mut wop),
                    };
                    drop(b);
                    return self.finish_step(s, segs, wop);
                }
                if live {
                    let mut walk = |sg: &[RSeg], w: &mut WOp, d: &mut Diags| {
                        let mut b = cell.borrow_mut();
                        descend(php_runtime::Slot::from_mut(&mut b), sg, 0, w, d, false)
                    };
                    match self.run_live(&Operand::fixed(), segs, &mut wop, &mut walk) {
                        Live::Walked(s, d) => {
                            diags = d;
                            s
                        }
                        Live::Over(r) => return r,
                    }
                } else {
                    let mut b = cell.borrow_mut();
                    let s = descend(
                        php_runtime::Slot::from_mut(&mut b),
                        segs,
                        0,
                        &mut wop,
                        &mut diags,
                        false,
                    );
                    drop(b);
                    s
                }
            }
            RBase::Undef => return Ok(Value::Null),
        };
        self.finish_write_walk(step, segs, wop, again, diags, quiet)
    }

    /// The end of a [`Vm::write_place_inner`] walk that reached `step`:
    /// the walk's diagnostics (dropped when `quiet`), the write-back of a
    /// compound assignment's result with a second, silent walk from `again`
    /// (the base, kept when such a walk may be needed), and the finished
    /// step.
    fn finish_write_walk(
        &mut self,
        step: Step,
        segs: &[RSeg],
        wop: WOp,
        again: Option<RBase>,
        diags: Diags,
        quiet: bool,
    ) -> VmResult<Value> {
        let appended = if matches!(wop, WOp::AssignOp(..)) {
            take_appended_segs(segs)
        } else {
            None
        };
        let flushed = if quiet {
            Ok(())
        } else {
            self.flush_diags(diags)
        };
        if let Err(t) = flushed {
            std::hint::cold_path();
            return Err(if let Some(b) = again {
                self.undo_rw_insert(b, segs, t)
            } else {
                rw_container_changed(&wop);
                t
            });
        }
        let changed = rw_container_changed(&wop);
        if changed {
            return Ok(Value::Null);
        }
        match (&step, &wop, again) {
            (Step::Done(cur), WOp::AssignOp(op, rhs), Some(again)) => {
                // The final slot lies inside the base's container: write the
                // result back with a second, silent walk.
                let nv = self.assign_op_value(*op, cur, rhs)?;
                let segs = appended.as_deref().unwrap_or(segs);
                return self.write_place_inner(again, segs, WOp::Assign(nv), true);
            }
            (Step::Err(WalkErr::StringOffsetObject), _, Some(again)) => {
                return self.assign_string_offset_object(&wop, |vm, w| {
                    vm.write_place_inner(again, segs, w, true)
                });
            }
            _ => {}
        }
        self.finish_step(step, segs, wop)
    }

    /// `zend_undefined_offset_write` / `zend_undefined_index_write`: when
    /// the "Undefined array key" warning throws (an error handler), the
    /// missing key is not added. The walk added it before reporting, so a
    /// silent unset walk removes it again, unless the handler already
    /// replaced the array (then only the orphaned copy holds it).
    #[cold]
    #[inline(never)]
    fn undo_rw_insert(&mut self, base: RBase, segs: &[RSeg], err: Throw) -> Throw {
        let unchanged = RW_UNDEF_WATCH
            .with(std::cell::Cell::take)
            .is_some_and(|a| a.refcount() > 1);
        if unchanged {
            let _ = self.write_place_inner(base, segs, WOp::Unset, true);
        }
        err
    }

    /// The binary operation of a compound assignment.
    pub(crate) fn assign_op_value(
        &mut self,
        op: BinaryOp,
        cur: &Value,
        rhs: &Value,
    ) -> VmResult<Value> {
        ops::binary_op(op, cur, rhs, self).map_err(|e| self.rt_throw(e))
    }

    /// Finishes a walk step taken inside a container reached through an
    /// object (a property slot, a reference or a handler's result). For
    /// [`WOp::AssignOp`] a final slot's current value comes back as
    /// `Step::Done`: the result is computed with all borrows released and
    /// written by walking the same container again (`walk`) silently.
    fn finish_native(
        &mut self,
        at: &Operand,
        step: Step,
        segs: &[RSeg],
        wop: WOp,
        appended: Option<Vec<RSeg>>,
        mut walk: impl FnMut(&[RSeg], &mut WOp, &mut Diags) -> Step,
    ) -> VmResult<Value> {
        if let (Step::Done(cur), WOp::AssignOp(op, rhs)) = (&step, &wop) {
            let nv = self.assign_op_value(*op, cur, rhs)?;
            let mut w = WOp::Assign(nv);
            let segs = appended.as_deref().unwrap_or(segs);
            let s = walk(segs, &mut w, &mut Vec::new());
            return self.finish_step(s, segs, w);
        }
        if matches!(step, Step::Err(WalkErr::StringOffsetObject)) {
            return self.assign_string_offset_object(&wop, |vm, mut w| {
                if at.gone() {
                    return Ok(Value::Null);
                }
                let s = walk(segs, &mut w, &mut Vec::new());
                vm.finish_step(s, segs, w)
            });
        }
        self.finish_step(step, segs, wop)
    }

    /// Walks inside one container (`walk` borrows it for the duration of
    /// a call), reports the walk's diagnostics and finishes the step.
    fn descend_with(
        &mut self,
        segs: &[RSeg],
        wop: WOp,
        walk: impl FnMut(&[RSeg], &mut WOp, &mut Diags) -> Step,
    ) -> VmResult<Value> {
        self.descend_held(&Operand::fixed(), segs, wop, walk)
    }

    /// [`Vm::descend_with`] from the value `at` points at, held before PHP
    /// code runs (`walk` finds it again).
    fn descend_held(
        &mut self,
        at: &Operand,
        segs: &[RSeg],
        wop: WOp,
        mut walk: impl FnMut(&[RSeg], &mut WOp, &mut Diags) -> Step,
    ) -> VmResult<Value> {
        let mut w = wop;
        // The write-back walk of `++`/`--` (see `QUIET_AT`).
        let quiet = QUIET_AT.with(std::cell::Cell::get) == Some(self.frames.len());
        let (s, diags) = if !quiet && self.live_walk(segs, &w) {
            match self.run_live(at, segs, &mut w, &mut walk) {
                Live::Walked(s, d) => (s, d),
                Live::Over(r) => return r,
            }
        } else {
            let mut diags = Vec::new();
            let s = walk(segs, &mut w, &mut diags);
            (s, diags)
        };
        let appended = if matches!(w, WOp::AssignOp(..)) {
            take_appended_segs(segs)
        } else {
            None
        };
        // What runs PHP code from here on: the warnings, the operation, an
        // object's handlers (the next op goes on from the fetch they are part
        // of).
        if !diags.is_empty()
            || match (&s, &w) {
                (Step::Done(cur), WOp::AssignOp(op, rhs)) => operation_runs_code(*op, cur, rhs),
                (Step::Obj(..), w) => {
                    matches!(w, WOp::FetchRw) || matches!(segs.last(), Some(RSeg::Here))
                }
                (Step::Err(WalkErr::StringOffsetObject), _) => true,
                _ => false,
            }
        {
            at.hold(self);
        }
        let flushed = if quiet {
            Ok(())
        } else {
            self.flush_diags(diags)
        };
        let changed = rw_container_changed(&w);
        flushed?;
        if changed {
            return Ok(Value::Null);
        }
        self.finish_native(at, s, segs, w, appended, walk)
    }

    /// Whether a write walk over `segs` doing `wop` runs live: an error
    /// handler could observe its diagnostics (see [`Vm::run_live`]).
    /// Unset walks and walks appending with `[]` (whose repeated walk would
    /// append again) keep collecting them.
    #[inline]
    fn live_walk(&self, segs: &[RSeg], wop: &WOp) -> bool {
        !self.error_handlers.is_empty()
            && !matches!(wop, WOp::Unset)
            && !segs.iter().any(|s| matches!(s, RSeg::Append))
    }

    /// Runs a write walk of one container (`walk`) the way php-src's
    /// opcodes go through it while an error handler is set: the walk stops
    /// at each diagnostic php-src raises in the middle of a fetch
    /// ([`Step::Pause`]), which is raised here with the container held;
    /// then, as php-src decides after it, the walk is repeated past it
    /// (the steps before it are done already and do not repeat their
    /// diagnostics), the fetch is given up (the handler freed or shared the
    /// array: the rest of the place is walked on a temporary null, as
    /// php-src's next opcodes get a null result), or the handler's
    /// exception ends the operation once the fetch it interrupted is
    /// complete.
    #[cold]
    #[inline(never)]
    fn run_live(
        &mut self,
        at: &Operand,
        segs: &[RSeg],
        wop: &mut WOp,
        walk: &mut dyn FnMut(&[RSeg], &mut WOp, &mut Diags) -> Step,
    ) -> Live {
        let (mut seg, mut phase) = (0, 0);
        loop {
            let mut diags = Vec::new();
            let step = with_mode(Mode::Live { seg, phase }, || walk(segs, wop, &mut diags));
            let p = match step {
                Step::Pause(p) => p,
                step => return Live::Walked(step, diags),
            };
            at.hold(self);
            if let Err(t) = self.flush_diags(diags) {
                return Live::Over(Err(t));
            }
            let (i, ph, level, msg, held, check) = match *p {
                Pause::Str(s) => return Live::Over(self.live_string_assign(s, segs, walk)),
                Pause::Fetch {
                    seg,
                    phase,
                    level,
                    msg,
                    held,
                    check,
                } => (seg, phase, level, msg, held, check),
            };
            let owners = |vm: &Self| held.refcount() as usize - vm.symtab_mirrors(&held);
            let before = owners(self);
            let raised = self.error(level, &msg);
            let gone = match check {
                // slow_index_convert_w / zend_undefined_index_write:
                // `GC_DELREF(ht) != 1` — a freed OR a captured/shared array
                // both abandon the write (the handler took a reference).
                // A variable mirrored in both a frame's CV and its attached
                // symbol table counts once (php-src's table holds an
                // `IS_INDIRECT` slot; bug79793).
                Check::Index => owners(self) != before,
                // zend_false_to_array_deprecated: given up only when the
                // handler freed the array (`GC_DELREF(ht) == 0`).
                Check::False | Check::Value => held.refcount() == 1,
            };
            drop(held);
            match raised {
                Err(t) => {
                    if !gone && check != Check::Index {
                        unwind_live(segs, wop, walk, i, ph);
                    }
                    return Live::Over(Err(t));
                }
                Ok(()) if gone => return Live::Over(self.live_give_up(i, check, segs, wop)),
                Ok(()) => (seg, phase) = (i, ph),
            }
        }
    }

    #[cold]
    fn symtab_mirrors(&self, _arr: &ZArray) -> usize {
        0
    }

    /// The "Undefined variable" warning of a read-modify-write of the
    /// undefined variable `name` (`$x op= v`, `$x++`).
    #[cold]
    fn rw_undefined_var(&mut self, name: &ZStr) -> VmResult<Option<Throw>> {
        match self.warning(&crate::exec::undefined_var_msg(name)) {
            Ok(()) => Ok(None),
            Err(t @ Throw::Exception(_)) => Ok(Some(t)),
            Err(t) => Err(t),
        }
    }

    /// The fetch of segment `seg` was given up after a diagnostic (the
    /// error handler freed or shared the array, see [`Vm::run_live`]): the
    /// opcode yields null, the following ones work on that temporary, and
    /// a final assignment does not happen.
    #[cold]
    #[inline(never)]
    fn live_give_up(
        &mut self,
        seg: usize,
        check: Check,
        segs: &[RSeg],
        wop: &mut WOp,
    ) -> VmResult<Value> {
        let last = seg + 1 == segs.len();
        if check == Check::False
            && (!last || matches!(wop, WOp::FetchRw | WOp::MakeRef | WOp::AssignRef(_)))
        {
            // `zend_fetch_dimension_address`'s `return_null` still reads an
            // undefined-variable offset.
            if let Some(name) = take_pending(segs, seg) {
                self.warning(&crate::exec::undefined_var_msg(&name))?;
            }
        }
        // Read by `Vm::fetch_rw` for a place ending in a dimension (a
        // property's `++` on the temporary throws instead).
        let rw_fetch =
            matches!(wop, WOp::FetchRw) && matches!(segs.last(), Some(RSeg::Dim(_) | RSeg::Append));
        let r = if last {
            match wop {
                WOp::MakeRef => Ok(Value::Reference(PhpRef::new(Value::Null))),
                _ => Ok(Value::Null),
            }
        } else {
            let w = std::mem::replace(wop, WOp::Unset);
            self.descend_temp(Value::Null, segs, seg + 1, w)
        };
        if rw_fetch {
            // `++`/`--` then act on the temporary (see `Vm::fetch_rw`).
            RW_SKIPPED.with(|c| c.set(true));
        }
        r
    }

    /// php-src's `zend_assign_to_string_offset` for a final assignment to a
    /// string offset that raises a diagnostic, raised here with the
    /// (separated) string held: when the error handler frees it the write
    /// is given up and the assignment yields null. The byte is then written
    /// by walking again (`walk`) with the one-byte value.
    #[cold]
    #[inline(never)]
    fn live_string_assign(
        &mut self,
        p: StrAssign,
        segs: &[RSeg],
        walk: &mut dyn FnMut(&[RSeg], &mut WOp, &mut Diags) -> Step,
    ) -> VmResult<Value> {
        let StrAssign {
            held,
            seg,
            dim,
            undef_dim,
            value,
            undef_value,
        } = p;
        let offset = if let Some(i) = dim.as_int() {
            i
        } else {
            // `zend_check_string_offset`.
            let mut d = Vec::new();
            if let Some(name) = &undef_dim {
                d.push((E_WARNING, crate::exec::undefined_var_msg(name)));
            }
            let off = string_offset(&dim, &mut d, false);
            self.flush_diags(d)?;
            if self.held_string_gone(seg, &held, segs, walk) {
                return Ok(Value::Null);
            }
            match off {
                Ok(o) => o,
                Err(e) => return Err(self.walk_err(e)),
            }
        };
        let len = i64::try_from(held.len()).unwrap_or(i64::MAX);
        if offset < -len {
            self.warning(&format!("Illegal string offset {offset}"))?;
            return Ok(Value::Null);
        }
        let value = value.deref();
        let bytes = if let Some(s) = value.as_str() {
            s.as_bytes().to_vec()
        } else {
            // `zval_try_get_string_func`, with the string held across
            // the value's warnings.
            if let Some(name) = &undef_value {
                self.warning(&crate::exec::undefined_var_msg(name))?;
            }
            let bytes = match value.kind() {
                Kind::Array(_) => {
                    self.warning("Array to string conversion")?;
                    b"Array".to_vec()
                }
                Kind::Object(_) => self.to_zstr(&value)?.as_bytes().to_vec(),
                _ => string_offset_value_bytes(&value),
            };
            if self.held_string_gone(seg, &held, segs, walk) {
                return Ok(Value::Null);
            }
            bytes
        };
        let Some(&c) = bytes.first() else {
            std::hint::cold_path();
            return Err(
                self.make_throw("Error", "Cannot assign an empty string to a string offset")
            );
        };
        if bytes.len() > 1 {
            self.warning("Only the first byte will be assigned to the string offset")?;
            if self.held_string_gone(seg, &held, segs, walk) {
                return Ok(Value::Null);
            }
        }
        // The repeated walk writes only if the place still holds this very
        // string (`held_string_step`): a short string has no count that
        // showed whether the handler freed it.
        HELD_STRING.with(|h| *h.borrow_mut() = Some((seg, held)));
        let mut w = WOp::Assign(Value::Str(ZStr::from_byte(c)));
        let s = walk(segs, &mut w, &mut Vec::new());
        HELD_STRING.with(|h| h.borrow_mut().take());
        self.finish_step(s, segs, w)
    }

    /// Whether the error handler freed the string a string-offset
    /// assignment holds across its diagnostics (`GC_DELREF(s) == 0` in
    /// `zend_assign_to_string_offset`). A counted string: the hold is its
    /// last handle. A string kept in its handle has no count: the place is
    /// probed by an unset walk, which creates nothing and stops at the
    /// string ("Cannot unset string offsets") when the place still holds
    /// this very string, and gives null when it does not
    /// (`held_string_step`). Through a property (whose unset could run
    /// magic methods) it is taken as not freed.
    fn held_string_gone(
        &mut self,
        seg: usize,
        held: &ZStr,
        segs: &[RSeg],
        walk: &mut dyn FnMut(&[RSeg], &mut WOp, &mut Diags) -> Step,
    ) -> bool {
        if held.is_counted() {
            return held.refcount() == 1;
        }
        if segs.iter().any(|s| matches!(s, RSeg::Prop(_))) {
            return false;
        }
        HELD_STRING.with(|h| *h.borrow_mut() = Some((seg, held.clone())));
        HELD_FOUND.with(|f| f.set(false));
        let mut probe = WOp::Unset;
        let _ = walk(segs, &mut probe, &mut Vec::new());
        HELD_STRING.with(|h| h.borrow_mut().take());
        // Gone unless the walk reached this very string: whatever stopped
        // it earlier (a missing key, another container in the way) means
        // the place no longer holds it.
        !HELD_FOUND.with(std::cell::Cell::get)
    }

    /// Continues a write walk at segment `i` inside a reference.
    fn descend_ref(&mut self, r: &PhpRef, segs: &[RSeg], i: usize, wop: WOp) -> VmResult<Value> {
        if matches!(segs.get(i), Some(RSeg::Here)) {
            // A fetch for writing ending at a reference a handler returned
            // (`&offsetGet`, `&__get`): the reference itself, as
            // `ZVAL_COPY(result, retval)` holds it; one nothing else holds
            // unwrapped (`zend_fetch_property_address`'s `ZVAL_UNREF`).
            if r.refcount() == 1 {
                return Ok(r.get());
            }
            return Ok(Value::Reference(r.clone()));
        }
        self.descend_with(segs, wop, |sg, w, d| {
            let mut b = r.borrow_mut();
            descend(php_runtime::Slot::from_mut(&mut b), sg, i, w, d, false)
        })
    }

    /// A write walk from a slot the caller owns: a compiled variable of a
    /// frame on C's ops (`ZEND_ASSIGN_DIM` and its kin).
    ///
    /// # Safety
    /// `slot` is valid and nothing else accesses it during the walk.
    pub(crate) unsafe fn descend_slot(
        &mut self,
        slot: *mut Value,
        segs: &[RSeg],
        wop: WOp,
    ) -> VmResult<Value> {
        // SAFETY: the caller's.
        unsafe { self.descend_operand(&Operand::fixed(), slot, segs, wop) }
    }

    /// [`Vm::descend_slot`] from the value `at` points at, which is in
    /// `slot`: when PHP code the walk runs takes it away, the walk goes on
    /// from a null that nothing else sees.
    ///
    /// # Safety
    /// As [`Vm::descend_slot`]'s.
    pub(crate) unsafe fn descend_operand(
        &mut self,
        at: &Operand,
        slot: *mut Value,
        segs: &[RSeg],
        wop: WOp,
    ) -> VmResult<Value> {
        let mut gone = Value::Null;
        let r = self.descend_held(at, segs, wop, |sg, w, d| {
            let slot = at.find(slot).unwrap_or(&raw mut gone);
            // SAFETY: the caller's.
            descend(
                php_runtime::Slot::from_mut(unsafe { &mut *slot }),
                sg,
                0,
                w,
                d,
                false,
            )
        });
        // (A fetch must not point into that null.)
        let lost = at.settle(slot).is_none();
        let r = r.map(|v| {
            if lost && v.as_indirect().is_some() {
                Value::Null
            } else {
                v
            }
        });
        r
    }

    /// A write walk on C's ops from the zval in `slot` over `segs` doing
    /// `wop`: `pending` the undefined compiled variable an offset reads
    /// (its segment and name: warned about when the walk reads it, as the
    /// handler reads `op2` once it has the container), `pending_value` the
    /// one `OP_DATA` reads.
    ///
    /// # Safety
    /// `slot` is a live zval no borrow covers.
    pub(crate) unsafe fn zend_walk_slot(
        &mut self,
        at: &Operand,
        slot: *mut Value,
        segs: Vec<RSeg>,
        pending: Option<(usize, ZStr)>,
        pending_value: Option<ZStr>,
        wop: WOp,
    ) -> VmResult<Value> {
        let mut segs = Segs {
            v: segs,
            reads: false,
        };
        if let Some((i, n)) = pending {
            segs.add_read(i, n);
        }
        if let Some(n) = pending_value {
            segs.add_read(VALUE, n);
        }
        // SAFETY: the caller's.
        unsafe { self.descend_operand(at, slot, &segs, wop) }
    }

    /// The end of [`Vm::zend_static_prop_write`] for a plain assignment to
    /// a property found before, one without set visibility: `value`
    /// verified against the property's type and stored in its `cell`
    /// (`zend_assign_to_typed_prop`); the value assigned.
    pub(crate) fn zend_static_cell_assign(
        &mut self,
        cell: Rc<RefCell<Value>>,
        value: Value,
    ) -> VmResult<Value> {
        self.write_place_inner(RBase::Cell(cell), &[], WOp::Assign(value), false)
    }

    /// `zend_fetch_static_property_address` for a write on C's ops, then
    /// `value` (read after the property is found, as `OP_DATA` is) and the
    /// write walk of `A::$name` (`sw`: the set-visibility check's kind).
    pub(crate) fn zend_static_prop_write(
        &mut self,
        cls: &Rc<crate::class::Class>,
        name: &ZStr,
        sw: StaticWrite,
        value: impl FnOnce(&mut Vm) -> VmResult<WOp>,
    ) -> VmResult<Value> {
        let cell = self.zend_static_prop_place(cls, name, sw, false)?;
        self.zend_static_write_at(cell, value)
    }

    /// The storage slot [`Vm::zend_static_prop_write`] writes, `reads` it
    /// first or not; `None` when the set visibility leaves nothing to write
    /// to.
    pub(crate) fn zend_static_prop_place(
        &mut self,
        cls: &Rc<crate::class::Class>,
        name: &ZStr,
        sw: StaticWrite,
        reads: bool,
    ) -> VmResult<Option<Rc<RefCell<Value>>>> {
        let (cell, fl) = self.static_prop_cell_flags(cls, name, reads)?;
        let kept_out = fl & crate::func::flags::SET_MASK != 0
            && self.check_static_set_access(cls, name, &cell, sw)?;
        Ok((!kept_out).then_some(cell))
    }

    /// The rest of [`Vm::zend_static_prop_write`], to the slot `cell`.
    pub(crate) fn zend_static_write_at(
        &mut self,
        cell: Option<Rc<RefCell<Value>>>,
        value: impl FnOnce(&mut Vm) -> VmResult<WOp>,
    ) -> VmResult<Value> {
        let base = cell.map_or(RBase::Undef, RBase::Cell);
        let wop = value(self)?;
        if let (WOp::AssignOp(op, rhs), RBase::Cell(cell)) = (&wop, &base) {
            // `.=` of a string or int on a string: `concat_function` with
            // `result == op1` extends it in place, typed or not
            // (`zend_binary_assign_op_typed_prop` makes sure of it).
            if *op == BinaryOp::Concat
                && rhs.ty_in(php_runtime::tymask::STRING | php_runtime::tymask::LONG)
            {
                if let Ok(mut b) = cell.try_borrow_mut() {
                    if let KindMut::Str(mut s) = b.kind_mut() {
                        match rhs.kind() {
                            Kind::Str(add) => s.append_str(add),
                            _ => s.append_long(rhs.as_int().unwrap_or_default()),
                        }
                        return Ok(Value::Str(s.clone()));
                    }
                }
            }
            if *op == BinaryOp::Add && !crate::typed_refs::static_prop_is_typed(cell) {
                if let (Some(rhs), Ok(mut b)) = (rhs.as_array(), cell.try_borrow_mut()) {
                    if let Some(r) = union_in_place(php_runtime::Slot::from_mut(&mut b), rhs) {
                        return Ok(r);
                    }
                }
            }
            // `zend_binary_assign_op_typed_prop` / `zend_binary_op`: the
            // current value with the operand, then assigned.
            let cur = cell.borrow().deref();
            let nv = match self.assign_op_value(*op, &cur, rhs) {
                Ok(nv) => nv,
                Err(t) if concats_in_place(*op, &cur) => return Err(t),
                Err(t) => {
                    drop(cur);
                    return Err(self.failed_assign_op_static(cell, t));
                }
            };
            drop(cur);
            return self.write_place_inner(base, &[], WOp::Assign(nv), false);
        }
        self.write_place_inner(base, &[], wop, false)
    }

    /// `zend_pre_incdec_property_zval` of a static property on C's ops
    /// (`ZEND_PRE_INC_STATIC_PROP` and its kin): the property found for
    /// writing (`zend_fetch_static_property_address`), its value
    /// incremented, written back with the typed-property overflow errors;
    /// the old value and the new.
    pub(crate) fn zend_static_prop_incdec(
        &mut self,
        cls: &Rc<crate::class::Class>,
        name: &ZStr,
        inc: bool,
    ) -> VmResult<(Value, Value)> {
        let (cell, fl) = self.static_prop_cell_flags(cls, name, true)?;
        let base = if fl & crate::func::flags::SET_MASK != 0
            && self.check_static_set_access(cls, name, &cell, StaticWrite::Indirect)?
        {
            RBase::Undef
        } else {
            RBase::Cell(cell.clone())
        };
        let old = cell.borrow().deref();
        let mut nv = old.clone();
        let step = if inc {
            ops::increment(&mut nv, self)
        } else {
            ops::decrement(&mut nv, self)
        };
        step.map_err(|e| self.rt_throw(e))?;
        let _guard = crate::typed_refs::IncDecGuard::new(inc, &old, &nv);
        // (`zend_incdec_typed_ref`: checked against every property the
        // reference belongs to, as a variable's.)
        let held = match &base {
            RBase::Cell(_) => cell.borrow().as_php_ref().cloned(),
            RBase::Undef => None,
        };
        let new = match held {
            Some(r) => self.assign_ref(&r, nv)?,
            None => self.write_place_inner(base, &[], WOp::Assign(nv), false)?,
        };
        Ok((old, new))
    }

    /// [`Vm::zend_walk_slot`] from object `o` (`$this->...`).
    pub(crate) fn zend_walk_obj(&mut self, o: Obj, segs: Vec<RSeg>, wop: WOp) -> VmResult<Value> {
        let segs = Segs {
            v: segs,
            reads: false,
        };
        self.obj_walk(o, &segs, 0, wop)
    }

    /// `zend_fetch_dimension_address_W`/`_RW` and
    /// `zend_fetch_property_address` on C's ops: segment `seg` of the
    /// container in `slot` fetched for writing (`rw`: for a
    /// read-modify-write), the result the element's or property's slot
    /// (`IS_INDIRECT`), or a value (an object's handler result).
    ///
    /// # Safety
    /// `slot` is a live zval no borrow covers.
    pub(crate) unsafe fn fetch_w_slot(
        &mut self,
        at: &Operand,
        slot: *mut Value,
        seg: RSeg,
        pending: Option<ZStr>,
        rw: bool,
    ) -> VmResult<Value> {
        let wop = if rw {
            WOp::FetchRw
        } else {
            WOp::Assign(Value::Null)
        };
        // SAFETY: the caller's.
        unsafe {
            self.zend_walk_slot(
                at,
                slot,
                vec![seg, RSeg::Here],
                pending.map(|n| (0, n)),
                None,
                wop,
            )
        }
    }

    /// Runs `f` (a fetch's walk) with its string-offset error saying "as an
    /// object" when `obj` (the op marked `ZEND_FETCH_DIM_OBJ`).
    pub(crate) fn with_dim_obj<R>(obj: bool, f: impl FnOnce() -> R) -> R {
        let saved = HERE_OBJ.with(|c| c.replace(obj));
        let r = f();
        HERE_OBJ.with(|c| c.set(saved));
        r
    }

    /// Runs `f` (a `ZEND_FETCH_LIST_W`'s walk) with its string-offset error
    /// about references.
    pub(crate) fn with_dim_ref<R>(f: impl FnOnce() -> R) -> R {
        let saved = HERE_REF.with(|c| c.replace(true));
        let r = f();
        HERE_REF.with(|c| c.set(saved));
        r
    }

    /// [`Vm::fetch_w_slot`] of a `ZEND_FETCH_DIM_*` whose `extended_value`
    /// is `kind` (`ZEND_FETCH_DIM_OBJ` 3, `ZEND_FETCH_DIM_INCDEC` 4: what
    /// its element is then used for, which a string offset's error names,
    /// `zend_wrong_string_offset_error`).
    pub(crate) unsafe fn fetch_w_slot_as(
        &mut self,
        at: &Operand,
        slot: *mut Value,
        seg: RSeg,
        pending: Option<ZStr>,
        rw: bool,
        kind: u32,
    ) -> VmResult<Value> {
        let saved = HERE_OBJ.with(|c| c.replace(kind == 3));
        let saved_incdec = HERE_INCDEC.with(|c| c.replace(kind == 4));
        // SAFETY: the caller's.
        let r = unsafe { self.fetch_w_slot(at, slot, seg, pending, rw) };
        HERE_OBJ.with(|c| c.set(saved));
        HERE_INCDEC.with(|c| c.set(saved_incdec));
        r
    }

    /// [`Vm::fetch_w_slot`] of a property of object `o` (`$this->name`).
    pub(crate) fn fetch_w_obj(
        &mut self,
        o: Obj,
        name: ZStr,
        rw: bool,
        dim: bool,
    ) -> VmResult<Value> {
        if !rw && !dim {
            if let Some(slot) = self.typed_prop_to_use_as_object(&o, &name)? {
                return Ok(slot);
            }
        }
        let wop = if rw {
            WOp::FetchRw
        } else {
            WOp::Assign(Value::Null)
        };
        self.zend_walk_obj(o, vec![RSeg::Prop(name), RSeg::Here], wop)
    }

    /// `ZEND_ASSIGN_DIM` on C's ops of a variable holding reference `src`
    /// (`$t = &$a; $a[] = $t;`): the walk from frame slot `slot` to the
    /// element `seg` fetches the container for writing before the value is read
    /// ([`WOp::AssignDeref`]), so a container the reference holds gets
    /// itself as the element.
    ///
    /// # Safety
    /// `slot` is a live frame slot, not reached through `src`'s borrow.
    pub(crate) unsafe fn descend_slot_deref(
        &mut self,
        slot: *mut Value,
        seg: &RSeg,
        src: PhpRef,
    ) -> VmResult<Value> {
        let segs = std::slice::from_ref(seg);
        // SAFETY: the caller's.
        let own = unsafe { &*slot }
            .as_php_ref()
            .is_some_and(|r| PhpRef::ptr_eq(r, &src));
        let mut wop = WOp::AssignDeref(Box::new(DeferredRead {
            src,
            own,
            hit: DeferredHit::None,
            old: Value::Null,
        }));
        let mut diags = Vec::new();
        // SAFETY: the caller's.
        let step = descend(
            php_runtime::Slot::from_mut(unsafe { &mut *slot }),
            segs,
            0,
            &mut wop,
            &mut diags,
            false,
        );
        let mut step = match (step, &wop) {
            (Step::Done(_), WOp::AssignDeref(d)) if matches!(d.hit, DeferredHit::Slot) => {
                Step::Done(store_self_reference(seg, &d.src).unwrap_or(Value::Null))
            }
            (s, _) => s,
        };
        let flushed = self.flush_diags(diags);
        if let WOp::AssignDeref(d) = &mut wop {
            if flushed.is_ok() && matches!(d.hit, DeferredHit::Ref(_)) {
                if let DeferredHit::Ref(r) = std::mem::replace(&mut d.hit, DeferredHit::None) {
                    step = Step::RefAssign(r, d.src.get());
                }
            }
        }
        let wop = wop.resolve_deferred();
        flushed?;
        self.finish_step(step, segs, wop)
    }

    /// Continues a write walk at segment `i` inside a temporary (a
    /// handler's non-reference result: the modification is lost).
    fn descend_temp(&mut self, mut v: Value, segs: &[RSeg], i: usize, wop: WOp) -> VmResult<Value> {
        if matches!(segs.get(i), Some(RSeg::Here)) {
            // A fetch for writing ending at a temporary: the value (a
            // reference nothing else holds unwrapped, `ZVAL_UNREF`).
            if let Some(r) = v.as_php_ref() {
                if r.refcount() == 1 {
                    return Ok(r.get());
                }
            }
            return Ok(v);
        }
        self.descend_with(segs, wop, |sg, w, d| {
            descend(php_runtime::Slot::from_mut(&mut v), sg, i, w, d, false)
        })
    }

    fn finish_step(&mut self, step: Step, segs: &[RSeg], wop: WOp) -> VmResult<Value> {
        match step {
            Step::Done(v) => Ok(v),
            Step::Err(e) => Err(self.walk_err(e)),
            Step::RefAssign(r, v) => {
                let v = self.assign_ref(&r, v);
                crate::gc::release_duplicate(Value::Reference(r));
                v
            }
            Step::Obj(o, i) => self.obj_walk(o, segs, i, wop),
            // Only live walks pause, and `Vm::run_live` handles that.
            Step::Pause(p) => match *p {
                Pause::Fetch { level, msg, .. } => {
                    self.error(level, &msg)?;
                    Ok(Value::Null)
                }
                Pause::Str(_) => Ok(Value::Null),
            },
        }
    }

    /// `ZEND_ASSIGN_OBJ_OP` with `.=` on an initialized plain public
    /// property slot holding a string ([`Vm::plain_property_slot`]: the
    /// slot `get_property_ptr_ptr` hands out, with no hook, magic method,
    /// native handler, lazy state or type involved), for the places the
    /// property cache does not cover (`$this->o->s .= 'x'`,
    /// `$list[$i]->name .= 'x'`): the string is extended in place like
    /// [`concat_in_place`] does. `None` leaves the operation to the generic
    /// read, operate and write-back path.
    fn plain_prop_concat(o: &Obj, name: &ZStr, rhs: &Value) -> Option<Value> {
        if !rhs.ty_in(php_runtime::tymask::STRING | php_runtime::tymask::LONG) {
            std::hint::cold_path();
            return None;
        }
        let data = object::data(o);
        let Some(idx) = Self::plain_property_slot(data, name, true, None) else {
            return Self::dynamic_prop_concat(data, name, rhs, true);
        };
        let mut slots = data.slots.borrow_mut();
        let r = match (slots.get_mut(idx).map(Value::kind_mut), rhs.kind()) {
            (Some(KindMut::Str(mut s)), Kind::Str(add)) => {
                s.append(add.as_bytes());
                Some(Value::Str(s.clone()))
            }
            // The digits go straight into the string (`ZStr::append_long`).
            (Some(KindMut::Str(mut s)), Kind::Int(i)) => {
                s.append_long(*i);
                Some(Value::Str(s.clone()))
            }
            _ => None,
        };
        drop(slots);
        r
    }

    /// `$o->name += $rhs` of two arrays, the property a public one without a
    /// type or a dynamic one: added to in place ([`union_in_place`]).
    #[inline(never)]
    fn plain_prop_union(o: &Obj, name: &ZStr, rhs: &ZArray) -> Option<Value> {
        let data = object::data(o);
        if let Some(idx) = Self::public_property_slot(data, name, true) {
            let mut slots = data.slots.borrow_mut();
            return union_in_place(php_runtime::Slot::from_mut(slots.get_mut(idx)?), rhs);
        }
        let types = php_runtime::tymask::ARRAY | php_runtime::tymask::REFERENCE;
        Self::dynamic_prop_slot(data, name, types, |slot| union_in_place(slot, rhs))
    }

    /// The typed reference the declared public property `name` of `o` holds,
    /// whether the property has a type itself or not.
    fn prop_typed_ref(o: &Obj, name: &ZStr) -> Option<PhpRef> {
        let pi = object::class_of(o).prop_map.get(name)?;
        if pi.flags != crate::func::flags::PUBLIC || pi.hooks.is_some() {
            return None;
        }
        crate::typed_refs::slot_typed_ref(o, pi.slot as usize)
    }

    /// Continues a write walk at an object.
    #[allow(clippy::too_many_lines)]
    pub(crate) fn obj_walk(
        &mut self,
        obj: Obj,
        segs: &[RSeg],
        i: usize,
        wop: WOp,
    ) -> VmResult<Value> {
        let last = i + 1 == segs.len();
        match &segs[i] {
            // A fetch for writing ending at an object: the object.
            RSeg::Here => Ok(Value::Object(obj)),
            RSeg::Prop(name) => {
                if last {
                    return match wop {
                        WOp::Assign(v) => {
                            // ZEND_ASSIGN_OBJ reads OP_DATA once it has the
                            // object.
                            if v.is_null() {
                                self.take_pending_value_warning(segs)?;
                            }
                            self.write_property_walk(&obj, name, v)
                        }
                        WOp::FetchRw => match self.native_read_property(
                            &obj,
                            name,
                            crate::ext::PropCtx::Compound,
                        )? {
                            // (A reference: the place of the result.)
                            Some(v) => Ok(v),
                            None => {
                                let obj = self.lazy_object_rw(obj, name)?;
                                self.fetch_property_rw(&obj, name, RwThrow::IncDec)
                            }
                        },
                        WOp::AssignOp(op, rhs) => {
                            // (`get_property_ptr_ptr()`, asked first.)
                            let obj = self.lazy_object_rw(obj, name)?;
                            if op == BinaryOp::Concat {
                                if let Some(r) = Self::plain_prop_concat(&obj, name, &rhs) {
                                    return Ok(r);
                                }
                            } else if op == BinaryOp::Add {
                                let sum = rhs
                                    .as_array()
                                    .and_then(|rhs| Self::plain_prop_union(&obj, name, rhs));
                                if let Some(r) = sum {
                                    return Ok(r);
                                }
                            }
                            // `zend_assign_op_overloaded_property` and the
                            // `get_property_ptr_ptr` path alike: read, operate,
                            // write back through the property handlers.
                            // A native class that answers with a reference has
                            // a place for the result (`get_property_ptr_ptr`
                            // returning a zval of its own).
                            let (cur, native) = match self.native_read_property(
                                &obj,
                                name,
                                crate::ext::PropCtx::Compound,
                            )? {
                                Some(v) => {
                                    if let Kind::Reference(r) = v.kind() {
                                        return self.assign_op_native_place(op, r, &rhs);
                                    }
                                    (v, true)
                                }
                                None => {
                                    if let Some(r) =
                                        self.assign_op_static_named(&obj, name, op, &rhs)?
                                    {
                                        return Ok(r);
                                    }
                                    (
                                        self.fetch_property_rw(&obj, name, RwThrow::Op(op, &rhs))?,
                                        false,
                                    )
                                }
                            };
                            let nv = match self.assign_op_value(op, &cur, &rhs) {
                                Ok(nv) => nv,
                                // `zend_binary_assign_op_typed_prop` keeps
                                // the checked UNDEF result; the handlers'
                                // path writes only on success.
                                Err(t) if native || concats_in_place(op, &cur) => return Err(t),
                                Err(t) => {
                                    drop(cur);
                                    return Err(self.failed_assign_op_prop(&obj, name, t));
                                }
                            };
                            cur.release();
                            // `zend_binary_assign_op_typed_ref`: checked as
                            // the reference's value, not the property's.
                            if !native {
                                if let Some(r) = Self::prop_typed_ref(&obj, name) {
                                    let done = self.assign_ref(&r, nv);
                                    crate::gc::release_duplicate(Value::Reference(r));
                                    return done;
                                }
                            }
                            self.write_property(&obj, name, nv)
                        }
                        // A name the class's native handlers answer for
                        // has no place to point at (`get_property_ptr_ptr`
                        // returning NULL): `zend_fetch_property_address`
                        // goes on with `read_property`'s temporary, the
                        // object untouched, and an assignment by reference
                        // has nothing to bind.
                        WOp::MakeRef => {
                            if Self::native_prop_listed(&obj, name) {
                                if let Some(v) = self.native_read_property(
                                    &obj,
                                    name,
                                    crate::ext::PropCtx::Write,
                                )? {
                                    return Ok(Value::Reference(PhpRef::new(v.deref())));
                                }
                            }
                            self.property_ref(&obj, name).map(Value::Reference)
                        }
                        WOp::AssignRef(r) => {
                            if Self::native_prop_listed(&obj, name)
                                && self
                                    .native_read_property(&obj, name, crate::ext::PropCtx::Write)?
                                    .is_some()
                            {
                                return Err(self.make_throw(
                                    "Error",
                                    "Cannot assign by reference to overloaded object",
                                ));
                            }
                            self.assign_property_ref(&obj, name, r)
                        }
                        WOp::Unset => {
                            self.unset_property(&obj, name)?;
                            Ok(Value::Null)
                        }
                        w @ WOp::AssignDeref(_) => {
                            self.obj_walk(obj, segs, i, w.resolve_deferred())
                        }
                    };
                }
                // Intermediate: native classes provide the container through
                // read_property (`get_property_ptr_ptr` returning NULL).
                let ctx = match wop {
                    WOp::Unset => crate::ext::PropCtx::Unset,
                    WOp::FetchRw | WOp::AssignOp(..) => crate::ext::PropCtx::ReadWrite,
                    _ => crate::ext::PropCtx::Write,
                };
                // Objects and references continue the walk; other values
                // fall back to the standard property storage.
                match self
                    .native_read_property(&obj, name, ctx)?
                    .map(Value::into_owned)
                {
                    Some(Owned::Object(o2)) => return self.obj_walk(o2, segs, i + 1, wop),
                    Some(Owned::Reference(r)) => return self.descend_ref(&r, segs, i + 1, wop),
                    // A native property without usable storage (virtual or
                    // write-restricted): as in `zend_fetch_property_address`
                    // with `get_property_ptr_ptr` returning NULL, the walk goes
                    // on with `read_property`'s temporary (DOM's
                    // `$node->previousSibling->nodeValue = ''` on a null
                    // sibling: "Attempt to assign property on null"; an
                    // interval's `$i->y[] = 1`: "Cannot use a scalar value
                    // as an array", no property made).
                    // So it does for any name an `ArrayObject` answers for
                    // (`ARRAY_AS_PROPS`), an `unset()` too: the object has
                    // no property of that name.
                    Some(other)
                        if Self::native_props_by_object(&obj)
                            || !matches!(wop, WOp::Unset)
                                && (Self::native_prop_without_ptr(&obj, name)
                                    || Self::native_prop_listed(&obj, name)) =>
                    {
                        return self.descend_temp(Value::from(other), segs, i + 1, wop);
                    }
                    _ => {}
                }
                self.typed_prop_dim_write_check(&obj, name, &segs[i + 1], &wop)?;
                match self.property_container(&obj, name, ctx, 1)? {
                    PropContainer::Declared(idx) => {
                        let obj = self.lazy_storage(&obj);
                        let walk = |sg: &[RSeg], w: &mut WOp, d: &mut Diags| {
                            let data = object::data(&obj);
                            let mut slots = data.slots.borrow_mut();
                            let slot = slots[idx].get_or_insert(Value::Null);
                            descend(php_runtime::Slot::from_mut(slot), sg, i + 1, w, d, false)
                        };
                        self.descend_with(segs, wop, walk)
                    }
                    PropContainer::Dynamic(key) => {
                        let obj = self.lazy_storage(&obj);
                        let walk = |sg: &[RSeg], w: &mut WOp, d: &mut Diags| {
                            let data = object::data(&obj);
                            let mut dynp = data.dynamic.borrow_mut();
                            let t = dynp
                                .get_or_insert_with(php_runtime::ZArray::init)
                                .make_mut();
                            let slot = t.lookup(key.clone());
                            descend(slot, sg, i + 1, w, d, false)
                        };
                        self.descend_with(segs, wop, walk)
                    }
                    PropContainer::Value(v) => match v.into_owned() {
                        Owned::Object(o2) => self.obj_walk(o2, segs, i + 1, wop),
                        other => {
                            let other = Value::from(other);
                            self.descend_temp(other, segs, i + 1, wop)
                        }
                    },
                }
            }
            seg @ (RSeg::Dim(_) | RSeg::Append) => {
                // An undefined-variable offset is read before the object's
                // handlers run (`zend_fetch_dimension_address`,
                // `ZEND_ASSIGN_DIM`, `zend_binary_assign_op_obj_dim`).
                // An exception the error handler throws there is held: the
                // opcode goes on, and the "Cannot use object ... as array"
                // error of an object without ArrayAccess is chained onto it
                // (`zend_throw_error` while `EG(exception)` is set).
                let mut held = None;
                if matches!(&seg, RSeg::Dim(v) if v.is_null()) {
                    if let Some(name) = take_pending(segs, i) {
                        held = self.rw_undefined_var(&name)?;
                    }
                }
                // `zend_binary_assign_op_obj_dim` reads OP_DATA next (a
                // warning raised while an exception is pending reaches no
                // handler: `zend_call_function` returns at once).
                if last && matches!(wop, WOp::AssignOp(..)) && held.is_none() {
                    held = self.held_value_warning(segs)?;
                }
                if let Some(t) = held {
                    if crate::ext::hooks_of(&obj).is_some() {
                        let keyopt = match seg {
                            RSeg::Dim(k) => Some(k),
                            _ => None,
                        };
                        if !last {
                            return Err(t);
                        }
                        return Err(self.native_dim_write_held(&obj, keyopt, &wop, t));
                    }
                    let assign_op = last && matches!(wop, WOp::AssignOp(..));
                    if self.instance_of(&obj, b"arrayaccess") {
                        // `zend_std_read_dimension` calls no `offsetGet()`
                        // with an exception pending and gives `NULL`.
                        return Err(if assign_op {
                            self.object_as_array_error(&obj, Some(t), false)
                        } else {
                            t
                        });
                    }
                    return Err(self.object_as_array_error(&obj, Some(t), assign_op));
                }
                let key = match seg {
                    RSeg::Dim(k) => k.clone(),
                    _ => Value::Null,
                };
                if let Some(h) = crate::ext::hooks_of(&obj) {
                    let keyopt = match seg {
                        RSeg::Dim(k) => Some(k),
                        _ => None,
                    };
                    if last {
                        match &wop {
                            WOp::Assign(v) => {
                                if let Some(f) = h.write_dimension {
                                    if v.is_null() {
                                        // `ZEND_ASSIGN_DIM` goes on with an
                                        // exception the "Undefined
                                        // variable" warning threw.
                                        if let Some(t) = self.held_value_warning(segs)? {
                                            std::hint::cold_path();
                                            return Err(
                                                self.native_dim_write_held(&obj, keyopt, &wop, t)
                                            );
                                        }
                                    }
                                    if f(self, &obj, keyopt, v)? {
                                        return Ok(v.clone());
                                    }
                                }
                            }
                            WOp::AssignRef(r) => {
                                if keyopt.is_some() {
                                    if let Some(f) = h.write_dimension {
                                        if f(self, &obj, keyopt, r)? {
                                            return Ok(r.clone());
                                        }
                                    }
                                }
                            }
                            WOp::Unset => {
                                if let (Some(f), Some(k)) = (h.unset_dimension, keyopt) {
                                    if f(self, &obj, k)? {
                                        return Ok(Value::Null);
                                    }
                                }
                            }
                            WOp::AssignOp(op, rhs) => {
                                // `zend_binary_assign_op_obj_dim`: read_dimension
                                // with BP_VAR_R (the hook context outside hook
                                // calls), operate, then write_dimension.
                                let op_read_key =
                                    if keyopt.is_none() { Some(&key) } else { keyopt };
                                if let (Some(f), Some(k)) = (h.read_dimension, op_read_key) {
                                    let cur = match f(self, &obj, k) {
                                        Ok(cur) => cur,
                                        Err(t) => {
                                            std::hint::cold_path();
                                            return Err(
                                                self.assign_op_read_threw(&obj, keyopt, &wop, t)
                                            );
                                        }
                                    };
                                    if let Some(cur) = cur {
                                        let nv = self.assign_op_value(*op, &cur.deref(), rhs)?;
                                        drop(cur);
                                        return self.obj_walk(
                                            obj.clone(),
                                            segs,
                                            i,
                                            WOp::Assign(nv),
                                        );
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    // `$o[][..] = v` and `&$o[]` read the appended dimension
                    // (no offset).
                    let read_key = if keyopt.is_none()
                        && (!last
                            || matches!(
                                wop,
                                WOp::MakeRef | WOp::AssignRef(_) | WOp::FetchRw | WOp::AssignOp(..)
                            )) {
                        Some(&key)
                    } else {
                        keyopt
                    };
                    if let (Some(f), Some(k)) = (h.read_dimension, read_key) {
                        if !last
                            || matches!(
                                wop,
                                WOp::FetchRw | WOp::MakeRef | WOp::AssignRef(_) | WOp::AssignOp(..)
                            )
                        {
                            let rw = matches!(wop, WOp::FetchRw | WOp::AssignOp(..));
                            self.dim_ctx = match (keyopt.is_none(), rw, &wop, last) {
                                (true, true, ..) => crate::ext::DimensionCtx::AppendRw,
                                (true, false, ..) => crate::ext::DimensionCtx::Append,
                                (false, true, ..) => crate::ext::DimensionCtx::ReadWrite,
                                (false, false, WOp::Unset, false) => {
                                    crate::ext::DimensionCtx::Unset
                                }
                                _ => crate::ext::DimensionCtx::Write,
                            };
                            let r = f(self, &obj, k);
                            self.dim_ctx = crate::ext::DimensionCtx::Read;
                            if let Some(v) = r? {
                                if last {
                                    return Ok(match wop {
                                        WOp::MakeRef => Value::Reference(match v.into_owned() {
                                            Owned::Reference(r) => r,
                                            o => {
                                                let o = Value::from(o);
                                                PhpRef::new(o)
                                            }
                                        }),
                                        WOp::AssignRef(ref r) => {
                                            if let Some(target_ref) = v.as_php_ref() {
                                                self.assign_ref(target_ref, r.clone())?;
                                            } else {
                                                std::hint::cold_path();
                                                return Err(self.make_throw(
                                                    "Error",
                                                    "Cannot assign by reference to an array dimension of an object",
                                                ));
                                            }
                                            r.clone()
                                        }
                                        _ => v.deref(),
                                    });
                                }
                                return match v.into_owned() {
                                    Owned::Object(o2) => self.obj_walk(o2, segs, i + 1, wop),
                                    Owned::Reference(rf) => self.descend_ref(&rf, segs, i + 1, wop),
                                    other => {
                                        let other = Value::from(other);
                                        self.descend_temp(other, segs, i + 1, wop)
                                    }
                                };
                            }
                        }
                    }
                }
                if !self.is_array_access(&obj) {
                    // `ZEND_ASSIGN_DIM` reads OP_DATA before
                    // `zend_std_write_dimension` throws.
                    let held = if last && matches!(&wop, WOp::Assign(v) if v.is_null()) {
                        self.held_value_warning(segs)?
                    } else {
                        None
                    };
                    let assign_op = last && matches!(wop, WOp::AssignOp(..));
                    return Err(self.object_as_array_error(&obj, held, assign_op));
                }
                if last {
                    let assign_ref = matches!(wop, WOp::AssignRef(_));
                    return match wop {
                        WOp::Assign(v) => {
                            if v.is_null() {
                                self.take_pending_value_warning(segs)?;
                            }
                            // (`zend_call_function()` with an exception
                            // pending calls nothing.)
                            if self.eg_exception_pending.is_none() {
                                self.offset_call_n(&obj, "offsetSet", [key, v.clone()])?;
                            }
                            Ok(v)
                        }
                        // `zend_binary_assign_op_obj_dim`: `$o[] op= v` reads
                        // `offsetGet(null)` (bug69955); the write-back then
                        // calls `offsetSet(null, ...)`.
                        WOp::FetchRw => {
                            let v = self.offset_call_raw_n(&obj, "offsetGet", [key.clone()])?;
                            OVERLOADED_RW.with(|c| c.set(Some((obj, key))));
                            Ok(v)
                        }
                        WOp::AssignOp(op, rhs) => {
                            // `zend_binary_assign_op_obj_dim` over
                            // `zend_std_read_dimension`/`write_dimension`
                            // (`$o[] op= v` passes a null offset to both).
                            let cur = match self.offset_call_raw_n(&obj, "offsetGet", [key.clone()])
                            {
                                Ok(cur) => cur,
                                // (`zend_std_read_dimension` gave `NULL`.)
                                Err(t) => {
                                    std::hint::cold_path();
                                    return Err(self.object_as_array_error(&obj, Some(t), false));
                                }
                            };
                            let nv = self.assign_op_value(op, &cur.deref(), &rhs)?;
                            drop(cur);
                            self.offset_call_n(&obj, "offsetSet", [key, nv.clone()])?;
                            Ok(nv)
                        }
                        WOp::Unset => {
                            self.call_method_name_n(&obj, "offsetUnset", [key])?;
                            Ok(Value::Null)
                        }
                        WOp::MakeRef | WOp::AssignRef(_) => {
                            let r = self.offset_call_raw_n(&obj, "offsetGet", [key])?;
                            let r = match r.into_owned() {
                                Owned::Reference(r) => r,
                                other => {
                                    let other = Value::from(other);
                                    // `zend_fetch_dimension_address` (W): an
                                    // object result is still usable.
                                    if !other.ty_in(php_runtime::tymask::OBJECT) {
                                        self.notice(&format!(
                                            "Indirect modification of overloaded element of {} has no effect",
                                            object::class_of(&obj).name
                                        ))?;
                                    }
                                    PhpRef::new(other)
                                }
                            };
                            if assign_ref {
                                // `ZEND_ASSIGN_REF`: the fetched dimension
                                // is not an INDIRECT slot.
                                return Err(self.make_throw(
                                    "Error",
                                    "Cannot assign by reference to an array dimension of an object",
                                ));
                            }
                            Ok(Value::Reference(r))
                        }
                        w @ WOp::AssignDeref(_) => {
                            self.obj_walk(obj, segs, i, w.resolve_deferred())
                        }
                    };
                }
                let r = self.offset_call_raw_n(&obj, "offsetGet", [key])?;
                match r.into_owned() {
                    Owned::Object(o2) => self.obj_walk(o2, segs, i + 1, wop),
                    Owned::Reference(rf) => {
                        let inner = rf.get();
                        if let Owned::Object(o2) = inner.into_owned() {
                            return self.obj_walk(o2, segs, i + 1, wop);
                        }
                        self.descend_ref(&rf, segs, i + 1, wop)
                    }
                    other => {
                        let other = Value::from(other);
                        // An increment walks twice (read, then write): the
                        // write walk reports. A fetch on C's ops walks once.
                        if !matches!(wop, WOp::FetchRw)
                            || matches!(segs.get(i + 1), Some(RSeg::Here))
                        {
                            self.notice(&format!(
                                "Indirect modification of overloaded element of {} has no effect",
                                object::class_of(&obj).name
                            ))?;
                        }
                        self.descend_temp(other, segs, i + 1, wop)
                    }
                }
            }
        }
    }

    // ------------------------------------------------------------------
    // Public place operations
    // ------------------------------------------------------------------

    /// The `BP_VAR_RW` read of a compound assignment's property
    /// (`zend_std_get_property_ptr_ptr`, `Zend/zend_object_handlers.c`):
    /// an error handler run by the "Undefined property" warning may define
    /// the property, and the operation then works on that value
    /// (`zend_assign_op_overloaded_property`). `after` says how the
    /// operation goes on when that handler throws (see
    /// [`Vm::rw_dynamic_threw`]).
    ///
    /// `obj` is an [`Vm::obj_walk`] temporary.
    fn fetch_property_rw(&mut self, obj: &Obj, name: &ZStr, after: RwThrow<'_>) -> VmResult<Value> {
        match self.rw_create_dynamic(obj, name, 1) {
            Ok(Some(v)) => return Ok(v),
            Ok(None) => {}
            Err(t) => return self.rw_dynamic_threw(obj, name, after, t),
        }
        let v = self.read_property(obj, name, FetchMode::Read)?;
        if v.is_null() && object::class_of(obj).magic.set.is_some() {
            self.rw_define_unset(obj, name);
        }
        if !v.is_null() || self.error_handlers.is_empty() {
            return Ok(v);
        }
        Ok(self.stored_in_scope(obj, name).unwrap_or(v))
    }

    /// The value that the property `name` of `obj` the calling scope sees has
    /// by now: in a parent's method its private one, not the child's.
    fn stored_in_scope(&self, obj: &Obj, name: &ZStr) -> Option<Value> {
        let scope = self.scope();
        let data = object::data(obj);
        match self.lookup_prop(&data.class, name, scope.as_ref()) {
            PropLookup::Found(pi) if pi.hooks.is_none() => {
                let slots = data.slots.borrow();
                let v = slots.get(pi.slot as usize)?.as_opt()?;
                Some(v.deref())
            }
            PropLookup::NotFound => {
                let table = data.dynamic.borrow();
                let v = table.as_ref()?.get_str(name)?;
                Some(v.deref())
            }
            _ => None,
        }
    }

    /// An error handler threw `t` at the dynamic-property deprecation or
    /// the "Undefined property" warning of a read-modify-write of the
    /// missing property `name`. `zend_std_get_property_ptr_ptr` adds it as
    /// null first (and keeps it), and the opcode goes on with the exception
    /// set: `++`/`--` still change it (`zend_pre_incdec_property_zval`; the
    /// exception is thrown once the result is written, see `RW_THROW`),
    /// and the other operators store their result (`concat_function`
    /// converts the null with `zval_try_get_string_func`, which does not
    /// fail).
    #[cold]
    #[inline(never)]
    fn rw_dynamic_threw(
        &mut self,
        obj: &Obj,
        name: &ZStr,
        after: RwThrow<'_>,
        t: Throw,
    ) -> VmResult<Value> {
        let cls = object::class_of(obj);
        let creatable = cls.flags
            & (crate::class::cflags::READONLY | crate::class::cflags::NO_DYNAMIC_PROPERTIES)
            == 0
            && !cls.is_enum();
        if !creatable || !matches!(t, Throw::Exception(_)) {
            return Err(t);
        }
        if stored_property(obj, name).is_none() {
            self.write_dynamic_prop(obj, name.clone(), Value::Null);
        }
        match after {
            RwThrow::IncDec => {
                // Pending through the increment, as `EG(exception)`: an
                // error it raises meanwhile (the null decrement's warning)
                // reaches no handler and is not displayed.
                let Throw::Exception(e) = &t else {
                    return Err(t);
                };
                let before = self.eg_exception_pending.replace(e.clone());
                RW_THROW.with(|c| c.set(Some((t, before))));
                Ok(Value::Null)
            }
            RwThrow::Op(op, rhs) => {
                if let Ok(nv) = self.assign_op_value(op, &Value::Null, rhs) {
                    self.write_dynamic_prop(obj, name.clone(), nv);
                }
                Err(t)
            }
        }
    }

    /// Raises the warning of the undefined variable pending as the value
    /// assigned by the walk over `segs` ([`Vm::place_assign_undef_cv`])
    /// before an object's final write (`offsetSet`, a native
    /// `write_dimension`, the property's), as `ZEND_ASSIGN_DIM` and
    /// `ZEND_ASSIGN_OBJ` read `OP_DATA` before calling the handlers.
    /// [`Vm::take_pending_value_warning`] for an opcode that goes on after
    /// an exception the error handler throws: that exception is returned
    /// (see [`Vm::rw_undefined_var`]); an exit or a fatal error stops at
    /// once.
    #[cold]
    fn held_value_warning(&mut self, segs: &[RSeg]) -> VmResult<Option<Throw>> {
        match take_pending(segs, VALUE) {
            Some(name) => self.rw_undefined_var(&name),
            None => Ok(None),
        }
    }

    /// The last step of `$o[k] = v` or `$o[k] op= v` on an object with
    /// native dimension handlers (`ArrayObject`, `SplFixedArray`, ...)
    /// after the "Undefined variable" warning of the offset or the value
    /// threw `held`: php-src goes on with the opcode, so the handler
    /// still writes (`spl_array_write_dimension()` appends for a null
    /// offset), and an error it throws is chained onto `held`
    /// (`zend_throw_exception_internal()` while `EG(exception)` is set).
    /// A method the class overrides in user code is not called
    /// (`zend_call_function()` returns at once with an exception
    /// pending), and neither does the handler then write. Returns the
    /// exception to throw.
    #[cold]
    #[inline(never)]
    fn native_dim_write_held(
        &mut self,
        obj: &Obj,
        key: Option<&Value>,
        wop: &WOp,
        held: Throw,
    ) -> Throw {
        let Throw::Exception(prev) = &held else {
            return held;
        };
        let Some(h) = crate::ext::hooks_of(obj) else {
            return held;
        };
        let cls = object::class_of(obj).clone();
        let user = |name: &[u8]| {
            cls.find_method(name)
                .is_some_and(|m| matches!(m.func, crate::func::Func::User(_)))
        };
        let r = self.with_diagnostics_lost(|vm| match wop {
            WOp::Assign(v) if !user(b"offsetset") => match h.write_dimension {
                Some(f) => f(vm, obj, key, v).map(|_| None),
                None => Ok(None),
            },
            WOp::AssignOp(op, rhs) => {
                // `zend_binary_assign_op_obj_dim`: read, operate, write.
                let k = key.cloned().unwrap_or(Value::Null);
                let cur = match h.read_dimension {
                    // A user `offsetGet()` is not called: the class's
                    // handler gives null or none (`NULL`).
                    _ if user(b"offsetget") => Ok(vm
                        .dim_read_failure_is_null(obj, true)
                        .then_some(Value::Null)),
                    Some(read) => read(vm, obj, &k),
                    None => Ok(None),
                };
                match (cur, h.write_dimension) {
                    (Ok(Some(cur)), Some(write)) => {
                        match vm.assign_op_value(*op, &cur.deref(), rhs) {
                            Ok(_) if user(b"offsetset") => Ok(None),
                            Ok(nv) => {
                                drop(cur);
                                write(vm, obj, key, &nv).map(|_| None)
                            }
                            Err(e) => Err(e),
                        }
                    }
                    (Ok(_), _) => {
                        let held = Throw::Exception(prev.clone());
                        Ok(Some(vm.object_as_array_error(obj, Some(held), false)))
                    }
                    (Err(Throw::Exception(new)), _) => {
                        crate::exceptions::chain_previous(&new, prev);
                        let new = Throw::Exception(new);
                        Ok(Some(if vm.dim_read_failure_is_null(obj, false) {
                            new
                        } else {
                            vm.object_as_array_error(obj, Some(new), false)
                        }))
                    }
                    (Err(e), _) => Err(e),
                }
            }
            _ => Ok(None),
        });
        match r {
            Ok(thrown) => thrown.unwrap_or(held),
            Err(Throw::Exception(new)) => {
                crate::exceptions::chain_previous(&new, prev);
                Throw::Exception(new)
            }
            Err(t) => t,
        }
    }

    /// Whether the `read_dimension` handler of `obj` gives null when it
    /// throws (`&EG(uninitialized_zval)`), so that `$o[k] op= v` goes on:
    /// `ArrayObject` and `ArrayIterator` always, `SplFixedArray` after a
    /// user `offsetGet()` (`user_get`). The others give `NULL`.
    #[cold]
    #[inline(never)]
    fn dim_read_failure_is_null(&self, obj: &Obj, user_get: bool) -> bool {
        self.instance_of(obj, b"arrayobject")
            || self.instance_of(obj, b"arrayiterator")
            || (user_get && self.instance_of(obj, b"splfixedarray"))
    }

    /// `zend_binary_assign_op_obj_dim` when reading the element threw
    /// `t`: where the handler gives null all the same, the operation and
    /// the write follow with the exception pending; elsewhere "Cannot use
    /// object of type X as array" is thrown on top.
    #[cold]
    #[inline(never)]
    fn assign_op_read_threw(
        &mut self,
        obj: &Obj,
        key: Option<&Value>,
        wop: &WOp,
        t: Throw,
    ) -> Throw {
        let user_get = object::class_of(obj)
            .find_method(b"offsetget")
            .is_some_and(|m| matches!(m.func, crate::func::Func::User(_)));
        if self.dim_read_failure_is_null(obj, user_get) {
            self.native_dim_write_held(obj, key, wop, t)
        } else {
            self.object_as_array_error(obj, Some(t), false)
        }
    }

    /// Runs `f` as php-src runs code while an exception is pending: the
    /// user error handler is not called (`zend_call_function()` returns at
    /// once, and `zend_error_impl()` then reports nothing), so a
    /// diagnostic `f` raises is neither shown nor kept for
    /// `error_get_last()`. Errors outside the handler's mask take the
    /// default path as before; a fatal error still stops.
    #[cold]
    #[inline(never)]
    pub(crate) fn with_diagnostics_lost<T>(&mut self, f: impl FnOnce(&mut Self) -> T) -> T {
        let lost = self.diagnostics_lost_begin();
        let r = f(self);
        self.diagnostics_lost_end(lost);
        r
    }

    /// [`Vm::with_diagnostics_lost`]'s start, for code that cannot run in
    /// a closure (an executor handler going on after an exception):
    /// pair it with [`Vm::diagnostics_lost_end`].
    #[cold]
    #[inline(never)]
    pub(crate) fn diagnostics_lost_begin(&mut self) -> LostDiagnostics {
        let mask = self
            .error_handlers
            .last()
            .filter(|h| !h.callback.is_null())
            .map_or(0, |h| h.mask);
        let reporting = self.error_reporting;
        self.error_reporting &= !mask;
        let saved = self
            .error_handlers
            .last_mut()
            .map(|h| std::mem::replace(&mut h.mask, 0));
        LostDiagnostics {
            mask,
            reporting,
            saved,
            last: self.last_error.clone(),
        }
    }

    /// Ends what [`Vm::diagnostics_lost_begin`] started.
    #[cold]
    #[inline(never)]
    pub(crate) fn diagnostics_lost_end(&mut self, l: LostDiagnostics) {
        let lost = self
            .last_error
            .as_ref()
            .is_some_and(|e| e.level & l.mask != 0);
        if lost {
            self.last_error = l.last;
        }
        self.error_reporting = l.reporting;
        if let (Some(m), Some(h)) = (l.saved, self.error_handlers.last_mut()) {
            h.mask = m;
        }
    }

    /// `place op= value` whose value threw `first` when read (an undefined
    /// variable's warning turned into an exception by the error handler):
    /// php-src's `ZEND_ASSIGN_*OP` handlers go on with null for the value
    /// (what `zval_undefined_cv()` gives back) while the exception is
    /// pending, so the place gets the result (`$g .= $g` stores `""`).
    /// `rest` is how that went on (run between
    /// [`Vm::diagnostics_lost_begin`] and its end). An operand type error
    /// is not raised (`zend_binop_error()` returns with `EG(exception)`
    /// set), nor that of a property whose type refuses the value
    /// (`zend_verify_property_type_error()`), which is then not stored; any
    /// other exception of the operation (`DivisionByZeroError`)
    /// is thrown with `first` as its previous one. Returns the exception
    /// to throw.
    #[cold]
    #[inline(never)]
    pub(crate) fn assign_op_after_failed_read(
        &mut self,
        first: Throw,
        rest: VmResult<Value>,
    ) -> Throw {
        let Throw::Exception(prev) = &first else {
            return first;
        };
        match rest {
            Ok(_) => first,
            Err(Throw::Exception(new)) => {
                let not_raised = object::class_of(&new).name.as_bytes() == b"TypeError"
                    && crate::exceptions::get_base_prop(&new, "message").is_some_and(|m| {
                        m.as_str().is_some_and(|s| {
                            let s = s.as_bytes();
                            s.starts_with(b"Unsupported operand types")
                                || (s.starts_with(b"Cannot assign ")
                                    && s.windows(13).any(|w| w == b" to property "))
                        })
                    });
                if not_raised {
                    first
                } else {
                    crate::exceptions::chain_previous(&new, prev);
                    Throw::Exception(new)
                }
            }
            Err(other) => other,
        }
    }

    /// An op whose operand read threw `first` (an error handler's exception
    /// at an "Undefined variable" warning), gone on with as C's handlers do,
    /// which look at `EG(exception)` only when they are done: `rest` is what
    /// is left of it, its diagnostics lost. Returns the exception to throw.
    #[cold]
    #[inline(never)]
    pub(crate) fn go_on_after_throw<T>(
        &mut self,
        first: Throw,
        rest: impl FnOnce(&mut Self) -> VmResult<T>,
    ) -> Throw {
        if !matches!(first, Throw::Exception(_)) {
            return first;
        }
        let r = self.with_diagnostics_lost(rest);
        self.assign_op_after_failed_read(first, r.map(|_| Value::Null))
    }

    /// The error of an array access on an object without `ArrayAccess`:
    /// `zend_bad_array_access` from `zend_std_write_dimension` and the
    /// other standard dimension handlers (`Zend/zend_object_handlers.c`),
    /// chained onto `held`, the exception already in flight, as
    /// `zend_throw_error` chains onto `EG(exception)`. `$o[k] op= v`
    /// throws twice (`zend_binary_assign_op_obj_dim`, `Zend/zend_execute.c`:
    /// `read_dimension` fails, then `zend_use_object_as_array`), the
    /// second error chained onto the first.
    #[cold]
    #[inline(never)]
    fn object_as_array_error(&mut self, obj: &Obj, held: Option<Throw>, assign_op: bool) -> Throw {
        let msg = format!(
            "Cannot use object of type {} as array",
            object::display_name(&object::class_of(obj).name)
        );
        let mut prev = match held {
            Some(Throw::Exception(o)) => Some(o),
            Some(t) => return t,
            None => None,
        };
        for _ in 0..usize::from(assign_op) {
            match self.make_throw("Error", &msg) {
                Throw::Exception(o) => {
                    if let Some(p) = &prev {
                        crate::exceptions::chain_previous(&o, p);
                    }
                    prev = Some(o);
                }
                t => return t,
            }
        }
        let t = self.make_throw("Error", &msg);
        if let (Throw::Exception(o), Some(p)) = (&t, &prev) {
            crate::exceptions::chain_previous(o, p);
        }
        t
    }

    fn take_pending_value_warning(&mut self, segs: &[RSeg]) -> VmResult<()> {
        match take_pending(segs, VALUE) {
            Some(name) => self.warning(&crate::exec::undefined_var_msg(&name)),
            None => Ok(()),
        }
    }

    /// [`Vm::fetch_dim`], `gone` telling whether an error handler of the
    /// offset's warning released a string container that is not counted
    /// (php-src holds the string across the warning, `GC_ADDREF`, and
    /// reads `null` once it was freed meanwhile; a counted one is told by
    /// its count; an interned one is never freed).
    #[allow(clippy::too_many_lines)]
    pub(crate) fn fetch_dim_held(
        &mut self,
        cur: Value,
        k: &Value,
        mode: FetchMode,
        gone: &dyn Fn(&ZStr) -> bool,
    ) -> VmResult<Value> {
        match cur.into_owned() {
            Owned::Array(a) => {
                let mut diags = Vec::new();
                // FETCH_DIM_IS (`??`, the containers of a nested isset())
                // converts like a read: only the final ISSET_ISEMPTY_DIM_OBJ
                // says "in isset or empty".
                let key = match key_of(k, &mut diags, KeyCtx::Read) {
                    Ok(k) => k,
                    Err(e) => {
                        self.flush_diags(diags)?;
                        return Err(self.walk_err(e));
                    }
                };
                self.flush_diags(diags)?;
                if let Some(v) = a.get(&key) {
                    Ok(v.deref())
                } else {
                    if mode != FetchMode::Is {
                        self.warning(&undefined_key_msg(&key))?;
                    }
                    Ok(Value::Null)
                }
            }
            Owned::Str(s) => {
                if mode == FetchMode::List {
                    // zend_fetch_dimension_address_read with is_list: a
                    // string is not destructured.
                    self.warning("Cannot use string as array")?;
                    return Ok(Value::Null);
                }
                let mut diags = Vec::new();
                let off = if mode == FetchMode::Is {
                    string_offset_is(k, &mut diags)
                } else {
                    string_offset(k, &mut diags, false).map(Some)
                };
                let warned = !diags.is_empty();
                let held = s.refcount();
                self.flush_diags(diags)?;
                // php-src holds a reference to the string while it warns:
                // when an error handler released all the others, the string
                // is freed and the result is null.
                if warned
                    && (held > 1 && s.refcount() == 1
                        || !s.is_counted() && !s.is_interned() && gone(&s))
                {
                    return Ok(Value::Null);
                }
                let off = match off {
                    Ok(Some(o)) => o,
                    Ok(None) => return Ok(Value::Null),
                    Err(e) => return Err(self.walk_err(e)),
                };
                let len = i64::try_from(s.len()).unwrap_or(i64::MAX);
                let real = if off < 0 { off + len } else { off };
                if real < 0 || real >= len {
                    if mode == FetchMode::Is {
                        return Ok(Value::Null);
                    }
                    self.warning(&format!("Uninitialized string offset {off}"))?;
                    return Ok(Value::Str(ZStr::empty()));
                }
                Ok(Value::Str(ZStr::from_byte(
                    s.as_bytes()[usize::try_from(real).unwrap_or(0)],
                )))
            }
            Owned::Object(o) => {
                if let Some(h) = crate::ext::hooks_of(&o) {
                    if mode == FetchMode::Is && !h.read_dimension_is {
                        if let Some(f) = h.has_dimension {
                            if let Some(false) = f(self, &o, k, false)? {
                                return Ok(Value::Null);
                            }
                        }
                    }
                    if let Some(f) = h.read_dimension {
                        self.dim_ctx = if mode == FetchMode::Is {
                            crate::ext::DimensionCtx::Is
                        } else {
                            crate::ext::DimensionCtx::Read
                        };
                        let r = f(self, &o, k);
                        self.dim_ctx = crate::ext::DimensionCtx::Read;
                        if let Some(v) = r? {
                            return Ok(v.deref());
                        }
                    }
                }
                if !self.is_array_access(&o) {
                    std::hint::cold_path();
                    return Err(self.make_throw(
                        "Error",
                        &format!(
                            "Cannot use object of type {} as array",
                            object::display_name(&object::class_of(&o).name)
                        ),
                    ));
                }
                if mode == FetchMode::Is {
                    let e = self.offset_call_n(&o, "offsetExists", [k.clone()])?;
                    if !self.to_bool(&e)? {
                        return Ok(Value::Null);
                    }
                }
                self.offset_call_n(&o, "offsetGet", [k.clone()])
            }
            Owned::Undef | Owned::Null => {
                if mode == FetchMode::Read {
                    self.warning("Trying to access array offset on null")?;
                }
                Ok(Value::Null)
            }
            other => {
                let other = Value::from(other);
                match mode {
                    FetchMode::Read => {
                        self.warning(&format!(
                            "Trying to access array offset on {}",
                            other.value_name()
                        ))?;
                    }
                    FetchMode::List => {
                        self.warning(&format!("Cannot use {} as array", other.type_name()))?;
                    }
                    FetchMode::Is => {}
                }
                Ok(Value::Null)
            }
        }
    }

    /// The last dimension of `isset()`/`empty()` (`zend_isset_dim_slow` and
    /// the array path of `ZEND_ISSET_ISEMPTY_DIM_OBJ`): `container[k]`'s
    /// answer.
    pub(crate) fn isset_dim_last(&mut self, c: Value, k: &Value, empty: bool) -> VmResult<bool> {
        match c.into_owned() {
            Owned::Array(a) => {
                // The lookup snapshot is Zend's temporary GC addref,
                // not an owner that survives a diagnostic callback.
                let guarded = k.ty_in(
                    php_runtime::tymask::DOUBLE
                        | php_runtime::tymask::UNDEF
                        | php_runtime::tymask::NULL,
                );
                let had_owner = guarded && a.refcount() > 1;
                let mut diags = Vec::new();
                let key = match key_of(k, &mut diags, KeyCtx::Isset) {
                    Ok(k) => k,
                    Err(e) => return Err(self.walk_err(e)),
                };
                // isset() does not emit the null-offset deprecation twice.
                self.flush_diags(diags)?;
                if had_owner && a.refcount() == 1 {
                    return Ok(empty);
                }
                match a.get(&key) {
                    None => Ok(empty),
                    Some(v) => {
                        let v = v.deref();
                        if empty {
                            Ok(!self.to_bool(&v)?)
                        } else {
                            Ok(!v.is_null())
                        }
                    }
                }
            }
            Owned::Str(s) => {
                let off = match k.kind() {
                    Kind::Int(i) => Some(*i),
                    Kind::Str(ks) => {
                        match php_runtime::numeric::is_numeric_string_ex(ks.as_bytes(), false) {
                            Some(n) => match n.value {
                                php_runtime::numeric::Number::Int(i) => Some(i),
                                php_runtime::numeric::Number::Float(_) => None,
                            },
                            None => None,
                        }
                    }
                    Kind::Float(d) => Some(self.isset_float_string_offset(*d)?),
                    Kind::Bool(b) => Some(i64::from(*b)),
                    Kind::Undef | Kind::Null => Some(0),
                    _ => None,
                };
                let len = i64::try_from(s.len()).unwrap_or(0);
                match off {
                    Some(o) => {
                        let real = if o < 0 { o + len } else { o };
                        if real < 0 || real >= len {
                            Ok(empty)
                        } else if empty {
                            Ok(s.as_bytes()[usize::try_from(real).unwrap_or(0)] == b'0')
                        } else {
                            Ok(true)
                        }
                    }
                    None => Ok(empty),
                }
            }
            Owned::Object(o) => {
                if let Some(f) = crate::ext::hooks_of(&o).and_then(|h| h.has_dimension) {
                    if let Some(r) = f(self, &o, k, empty)? {
                        return Ok(if empty { !r } else { r });
                    }
                }
                if !self.is_array_access(&o) {
                    std::hint::cold_path();
                    return Err(self.make_throw(
                        "Error",
                        &format!(
                            "Cannot use object of type {} as array",
                            object::display_name(&object::class_of(&o).name)
                        ),
                    ));
                }
                let e = self.offset_call_n(&o, "offsetExists", [k.clone()])?;
                let exists = self.to_bool(&e)?;
                if !empty {
                    return Ok(exists);
                }
                if !exists {
                    return Ok(true);
                }
                let v = self.offset_call_n(&o, "offsetGet", [k.clone()])?;
                Ok(!self.to_bool(&v)?)
            }
            _ => Ok(empty),
        }
    }

    /// `zval_get_long_ex(offset, /* is_strict */ true)` on a float offset
    /// of a string in `isset()/empty()` (`zend_isset_dim_slow`): the
    /// not-representable warning, then the precision-loss deprecation.
    #[cold]
    fn isset_float_string_offset(&mut self, d: f64) -> VmResult<i64> {
        let l = php_runtime::convert::dval_to_lval_silent(d);
        let shown = php_runtime::float::format_double(d, -1, false);
        if !d.is_finite() || !crate::typecheck::fits_long(d) {
            self.warning(&format!(
                "The float {shown} is not representable as an int, cast occurred"
            ))?;
        }
        if !php_runtime::convert::is_long_compatible(d, l) {
            self.error(
                E_DEPRECATED,
                &format!("Implicit conversion from float {shown} to int loses precision"),
            )?;
        }
        Ok(l)
    }
}

/// Where a property's value lives for nested writes.
pub(crate) enum PropContainer {
    /// A declared property slot.
    Declared(usize),
    /// A dynamic property.
    Dynamic(ArrayKey),
    /// A value returned by `__get` (modifications are lost).
    Value(Value),
}

/// The value stored for `$obj->name` (a declared slot without hooks, or a
/// dynamic property), bypassing magic; `None` when unset or when `__get()`
/// or a lazy initializer would be involved.
fn stored_property(obj: &Obj, name: &ZStr) -> Option<Value> {
    let d = object::data(obj);
    if d.class.magic.get.is_some() || !d.not_lazy() {
        std::hint::cold_path();
        return None;
    }
    match d.class.prop_map.get(name) {
        Some(pi) if pi.hooks.is_none() => d
            .slots
            .borrow()
            .get(pi.slot as usize)
            .and_then(|s| s.as_opt().map(Value::deref)),
        Some(_) => None,
        None => d
            .dynamic
            .borrow()
            .as_ref()
            .and_then(|t| t.get(&ArrayKey::Str(name.clone())).map(Value::deref)),
    }
}

pub(crate) mod propcache;

#[cfg(test)]
mod tests;

thread_local! {
    /// The string the repeated walk of a string-offset assignment
    /// (`Vm::live_string_assign`) must find as the container of segment
    /// `.0`, set for that walk only.
    static HELD_STRING: std::cell::RefCell<Option<(usize, ZStr)>> =
        const { std::cell::RefCell::new(None) };
    /// Whether the walk found that string where it was expected.
    static HELD_FOUND: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The repeated walk of a string-offset assignment at the string's
/// segment: when the place no longer holds that very string (the error
/// handler replaced or freed it; for a string kept in its handle, a
/// different value), the result is null and nothing is written, as
/// `zend_assign_to_string_offset` finds the string freed
/// (`GC_DELREF(s) == 0`). `None` for every other walk.
#[inline]
fn held_string_step(v: &Value, i: usize) -> Option<Step> {
    HELD_STRING.with(|h| {
        let mut h = h.try_borrow_mut().ok()?;
        if !matches!(&*h, Some((at, _)) if *at == i) {
            std::hint::cold_path();
            return None;
        }
        let (_, held) = h.take()?;
        if matches!(v.kind(), Kind::Str(s) if ZStr::ptr_eq(s, &held)) {
            HELD_FOUND.with(|f| f.set(true));
            None
        } else {
            Some(Step::Done(Value::Null))
        }
    })
}

/// What [`Vm::diagnostics_lost_begin`] changed, for
/// [`Vm::diagnostics_lost_end`] to restore.
pub(crate) struct LostDiagnostics {
    mask: i64,
    reporting: i64,
    saved: Option<i64>,
    last: Option<crate::vm::LastError>,
}
