// Derived from php-src Zend/zend_gc.c, Zend/zend_gc.h, Zend/zend_variables.h. Similarity metric to original: 16%
//   Copyright © Zend Technologies Ltd., a subsidiary company of Perforce Software, Inc., and Contributors.
//   Authors: David Wang <planetbeing@gmail.com>, Dmitry Stogov <dmitry@php.net>
//   (Zend/zend_variables.h) Authors: Andi Gutmans <andi@php.net>, Zeev Suraski <zeev@php.net>, Dmitry Stogov <dmitry@php.net>
// Rust port: Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// SPDX-License-Identifier: BSD-3-Clause
//! The cycle garbage collector (`Zend/zend_gc.c`).
//!
//! Values are reference counted with `Rc` ([`php_runtime::Obj`],
//! [`php_runtime::ZArray`], [`php_runtime::PhpRef`]), so reference cycles
//! (`$o->self = $o`, `$a[] = &$a`, a closure capturing the object it is
//! stored in, ...) never reach a zero count on their own. This module finds
//! and breaks them with the synchronous algorithm of Bacon & Rajan that
//! php-src implements:
//!
//! 1. **Candidates.** The subgraph reachable from the *possible roots*:
//!    nodes whose count was decremented to a non-zero value (recorded by
//!    [`possible_root`] and by what `php-runtime` releases), for an
//!    explicit `gc_collect_cycles()` as for a run the threshold starts: a
//!    cycle is found only when a release site buffered one of its nodes,
//!    as in php-src. They are kept in php-src's root buffer ([`ref_roots`]:
//!    freed slots are reused last-in first-out, `gc_compact` fills holes
//!    with the last entries), because the buffer order is the order in
//!    which garbage is destructed.
//! 2. **Trial deletion.** Rust cannot decrement an `Rc` without freeing, so
//!    instead of php-src's "mark grey" pass the collector counts, for every
//!    candidate node, the references that come from *other candidate nodes*
//!    (`internal`). A node whose `strong_count` exceeds its internal count
//!    (plus the collector's own handle) is referenced from outside the
//!    subgraph: it is live, and so is everything reachable from it ("scan
//!    black"). Every other node is garbage ("white"). In particular a shared
//!    array or reference is only ever freed when *all* its handles are
//!    owned by garbage.
//! 3. **Destructors.** Garbage objects whose `__destruct` has not run yet are
//!    handled with php-src's two-pass protocol: their destructors run first
//!    (through [`Vm::call_destructor`], setting `oflags::DESTRUCTED`), the
//!    data reachable from them is excluded from this pass (it may be
//!    resurrected), and the collection is re-run once afterwards
//!    (`GC_DTOR_GARBAGE`, `should_rerun_gc`).
//! 4. **Freeing.** Cycles are broken by emptying the garbage objects'
//!    property tables and native state and the garbage references' values;
//!    `Rc` then frees everything, running the usual `ObjectData` teardown
//!    (handle recycling, `weakref::object_freed`).
//!
//! Native state (`ObjectData::internal`) is enumerated through
//! [`GcTraverse`] implementations registered per state type with
//! [`register_traverse`] — the equivalent of the `get_gc` object handler.
//!
//! Collections are triggered explicitly (`gc_collect_cycles()`) or when the
//! root buffer reaches the threshold (10001 roots, adapted like
//! `gc_adjust_threshold`); the latter is only noted when the root arrives
//! (the collector cannot run inside `Drop`) and performed by the VM at the
//! next safe point through [`Vm::gc_safe_point`].

mod builtins;
mod collect;
mod dtor_fiber;
mod graph;
mod traverse;

#[cfg(test)]
mod tests;

pub(crate) use dtor_fiber::forget_dtor_fiber;
pub use traverse::{register_traverse, register_traverse_with, GcTraverse, GcVisitor};

use crate::object::{oflags, ObjectData};
use crate::vm::{Vm, VmResult};
use php_runtime::Kind;
use php_runtime::{ref_roots, Obj, Value};
use std::cell::{Cell, RefCell};
use std::time::{Duration, Instant};

/// `GC_DEFAULT_BUF_SIZE`.
const DEFAULT_BUF_SIZE: usize = 16 * 1024;
/// `GC_BUF_GROW_STEP`.
const BUF_GROW_STEP: usize = 128 * 1024;
/// `GC_MAX_BUF_SIZE`.
const MAX_BUF_SIZE: usize = 0x4000_0000;
/// `GC_THRESHOLD_DEFAULT` (10000 roots + `GC_FIRST_ROOT`).
const THRESHOLD_DEFAULT: usize = 10_001;
/// `GC_THRESHOLD_STEP`.
const THRESHOLD_STEP: usize = 10_000;
/// `GC_THRESHOLD_MAX`.
const THRESHOLD_MAX: usize = 1_000_000_000;
/// `GC_THRESHOLD_TRIGGER`: a run collecting fewer nodes raises the threshold.
const THRESHOLD_TRIGGER: i64 = 100;
/// `GC_THRESHOLD_COST_RATIO`: a run may traverse this many live nodes per
/// root added since the last run.
const THRESHOLD_COST_RATIO: usize = 8;
/// `GC_FIRST_ROOT`.
const FIRST_ROOT: usize = 1;

/// Whether `o` is in the root buffer ([`oflags::GC_ROOTED`]): buffering it
/// again would change nothing.
#[cfg(test)]
pub(crate) fn is_rooted(o: &Obj) -> bool {
    o.downcast_ref::<ObjectData>()
        .is_some_and(|d| d.flags.get() & oflags::GC_ROOTED != 0)
}

/// Collector state (`zend_gc_globals`).
#[allow(clippy::struct_excessive_bools)] // mirrors php-src's flags
struct GcState {
    /// `gc_enabled` (`zend.enable_gc`).
    enabled: bool,
    /// `gc_protected`: no roots are recorded (until the GC is first enabled,
    /// or after a fatal error).
    protected: bool,
    /// `gc_active`: a collection is running.
    active: bool,
    /// `gc_full`: the buffer overflowed.
    full: bool,
    /// `gc_runs`.
    runs: u64,
    /// `collected`.
    collected: u64,
    /// `gc_threshold`.
    threshold: usize,
    /// `gc_base_threshold`: the threshold from the collected counts, before
    /// the cost of the live graph is added (kept across requests).
    base_threshold: usize,
    /// `visited`: the nodes the last pass traversed.
    visited: usize,
    /// `buf_size`.
    buf_size: usize,
    /// Arrays that were made to contain themselves (see
    /// [`self_array_created`]), weakly; dead entries are pruned as it grows.
    self_arrays: Vec<php_runtime::WeakZArray>,
    /// Prune [`GcState::self_arrays`] when it grows past this.
    self_arrays_prune_at: usize,
    /// The buffer reached the threshold: an automatic run is due at the
    /// next safe point (`gc_possible_root_when_full`), and its roots are set
    /// aside ([`ref_roots::set_aside`]).
    due: bool,
    /// `activated_at`.
    activated_at: Instant,
    /// `collector_time`.
    collector_time: Duration,
    /// `dtor_time`.
    dtor_time: Duration,
    /// `free_time`.
    free_time: Duration,
}

impl Default for GcState {
    fn default() -> Self {
        GcState {
            enabled: false,
            protected: true,
            active: false,
            full: false,
            runs: 0,
            collected: 0,
            threshold: THRESHOLD_DEFAULT,
            base_threshold: THRESHOLD_DEFAULT,
            visited: 0,
            buf_size: DEFAULT_BUF_SIZE,
            self_arrays: Vec::new(),
            self_arrays_prune_at: 16,
            due: false,
            activated_at: Instant::now(),
            collector_time: Duration::ZERO,
            dtor_time: Duration::ZERO,
            free_time: Duration::ZERO,
        }
    }
}

thread_local! {
    static STATE: RefCell<GcState> = RefCell::new(GcState::default());
    /// Set when an automatic run is due; setting it also raises the
    /// executor's safe-point flag (`crate::interrupt::raise_safe_point`).
    static WANT_RUN: Cell<bool> = const { Cell::new(false) };
}

/// Runs `f` on the collector state, and tells the root buffer how many slots
/// roots may take from then on without asking ([`note_when_full`]), as it is
/// left.
fn with_state<R>(f: impl FnOnce(&mut GcState) -> R) -> Option<R> {
    STATE
        .try_with(|cell| {
            let mut s = cell.try_borrow_mut().ok()?;
            let r = f(&mut s);
            ref_roots::set_limit(s.limit());
            Some(r)
        })
        .ok()
        .flatten()
}

impl GcState {
    /// The first slot that a root may not take before [`note_when_full`]: the
    /// buffer grows then (`GC_HAS_NEXT_UNUSED`), or a run becomes due
    /// (`GC_HAS_NEXT_UNUSED_UNDER_THRESHOLD`).
    #[inline]
    fn limit(&self) -> usize {
        if self.may_run() {
            self.buf_size.min(self.threshold)
        } else {
            self.buf_size
        }
    }

    /// Whether reaching the threshold starts a run.
    #[inline]
    fn may_run(&self) -> bool {
        self.enabled && !self.active && !self.due
    }
}

/// Roots are recorded while the buffer is not protected.
fn sync_recording() {
    if let Some(on) = with_state(|s| !s.protected) {
        ref_roots::set_recording(on);
    }
}

/// `gc_enable()`: turns the collector on or off; returns the old setting.
/// The first enabling unprotects the root buffer (`gc_reset`).
pub fn set_enabled(on: bool) -> bool {
    let old = with_state(|s| {
        let old = s.enabled;
        s.enabled = on;
        if on && s.protected && !s.active {
            s.protected = false;
            s.full = false;
        }
        old
    });
    sync_recording();
    old.unwrap_or(false)
}

/// `gc_enabled()`.
#[must_use]
pub fn enabled() -> bool {
    with_state(|s| s.enabled).unwrap_or(false)
}

/// `gc_protect()`: stops (or resumes) recording roots, e.g. after a fatal
/// error. Returns the old setting.
pub fn set_protected(on: bool) -> bool {
    let old = with_state(|s| std::mem::replace(&mut s.protected, on)).unwrap_or(true);
    sync_recording();
    old
}

/// Whether a collection is running (`gc_status()["running"]`).
#[must_use]
pub fn running() -> bool {
    with_state(|s| s.active).unwrap_or(false)
}

/// `gc_check_possible_root()`: records `v` — whose count is about to be
/// decremented to a non-zero value — as a possible cycle root.
///
/// Call it with the old value at the engine's release sites (assignment
/// overwrite, `unset`, scope exit, element/property overwrite or removal)
/// *before* dropping it; the `_nogc` sites of php-src (temporaries) do not
/// call it. An array or an object that stays held elsewhere is buffered unless
/// its header says that it is buffered already or never a root
/// (`GC_MAY_LEAK`; [`ref_roots::array_released`]).
/// The last handle of an array or a reference needs nothing here: its
/// release (`rc_dtor_func`) notes what it held, whoever drops it
/// ([`php_runtime::array::EngineRelease`]).
/// Cheap, inline: the release of a last handle (the common case of an
/// overwritten variable) is a count test, and that of a shared array or
/// object already buffered a count test and a test of its mark.
#[inline]
pub fn possible_root(v: &Value) {
    match v.kind() {
        Kind::Object(o) => root_obj(o),
        Kind::Array(a) => possible_root_array(a),
        _ => {}
    }
}

/// `gc_check_possible_root` of a value `ZEND_RETURN` moved out of its
/// compiled variable: php-src copies it (`Z_ADDREF`) and the variable's
/// release at the frame's end (`i_free_compiled_variables`) buffers it,
/// held by the return value (a top frame's move calls `gc_possible_root`
/// alike): an array or object not buffered yet becomes a possible root.
#[inline(always)]
#[allow(clippy::inline_always)] // a type test on every return of a variable
pub(crate) fn returned_cv_root(v: &Value) {
    match v.kind() {
        Kind::Array(a) if a.gc_root_mark() == 0 => ref_roots::array_released(a),
        Kind::Object(o) => root_unless_rooted(o),
        _ => {}
    }
}

/// [`possible_root`] of an object.
#[inline]
pub(crate) fn possible_root_obj(o: &Obj) {
    root_obj(o);
}

/// [`possible_root_obj`] of an object whose count the caller knows to be 2
/// or more (it stays referenced after this handle's release): the test of
/// its mark inline, without the call and the count's second load.
#[inline(always)]
#[allow(clippy::inline_always)] // a flag test in a `foreach` step
pub(crate) fn possible_root_held_obj(o: &Obj) {
    debug_assert!(o.refcount() >= 2);
    root_unless_rooted(o);
}

/// Buffers `o`, which stays referenced, unless its mark says that it is in
/// the buffer already (or it is no object of the VM's: never a root). Its
/// type is tested once, here.
#[inline(always)]
#[allow(clippy::inline_always)] // a type test and a flag test
fn root_unless_rooted(o: &Obj) {
    if let Some(d) = o.downcast_ref::<ObjectData>() {
        if php_runtime::hint::unexpected(d.flags.get() & oflags::NO_NEW_ROOT == 0) {
            // SAFETY: an `ObjectData`, as just found.
            unsafe { root_shared_obj(o) }
        }
    }
}

/// [`PhpObject::possible_root`](php_runtime::PhpObject::possible_root) of the
/// VM's objects: what php-runtime calls for an object held by an array or a
/// reference whose last handle goes. The root buffer is written and nothing
/// else ([`root_shared_obj`]); a run that is due by it waits for the next
/// safe point ([`note_when_full`]).
///
/// # Safety
/// `o` is an object of the VM's, held by somebody else than the handle that
/// goes.
#[inline]
pub(crate) unsafe fn possible_root_vm_obj(o: &Obj) {
    // SAFETY: the caller's.
    unsafe {
        if crate::object::data_unchecked(o).flags.get() & oflags::NO_NEW_ROOT == 0 {
            root_shared_obj(o);
        }
    }
}

/// Releases an array value (`zval_ptr_dtor`): a possible root when others
/// hold it, else destroyed (`zend_array_destroy`).
#[inline]
pub(crate) fn release_array(a: php_runtime::ZArray) {
    possible_root_array(&a);
    drop(a);
}

/// [`possible_root`] of an array handle.
#[inline]
pub(crate) fn possible_root_array(a: &php_runtime::ZArray) {
    if a.refcount() > 1 && a.gc_root_mark() == 0 {
        ref_roots::array_released(a);
    }
}

/// `GC_TRY_DTOR_NO_REF(pieces)` at the end of `php_implode()`
/// (ext/standard/string.c): the function holds its own reference on an
/// array of two or more elements while it joins them and drops it as a
/// release that buffers the array as a possible root whatever its count,
/// so an array that outlives the call (a variable's, a literal's) is one
/// more root in `gc_status()`. A temporary the call was given is freed
/// after it, and its root goes with it (`GC_REMOVE_FROM_BUFFER`).
#[inline]
pub fn implode_released(pieces: &php_runtime::ZArray) {
    if pieces.len() >= 2 && pieces.gc_root_mark() == 0 {
        ref_roots::array_released(pieces);
    }
}

pub(crate) use traverse::{
    free_block_state, is_traversed, root_block_state, root_closure_state, root_native_state,
    root_statics,
};

/// `zend_array_sort_ex`: an array of more than one element is held while it
/// is sorted, and letting go of it makes it a possible root.
#[inline]
pub fn sorted_array(a: &php_runtime::ZArray) {
    if a.len() > 1 && a.gc_root_mark() == 0 {
        ref_roots::array_released(a);
    }
}

/// What `php_splice()` returns it has copied, and the array's own handle of
/// each element, let go of after that, makes it a possible root.
pub fn spliced_out(removed: &php_runtime::HashTable) {
    for v in removed.values() {
        match v.kind() {
            Kind::Array(a) if a.gc_root_mark() == 0 => ref_roots::array_released(a),
            Kind::Object(o) => root_unless_rooted(o),
            Kind::Reference(r) => ref_roots::check_possible_root(r),
            _ => {}
        }
    }
}

/// Drops `v`, an extra handle of a reference that stays bound elsewhere
/// (e.g. the unused result of `$a = &$b`), without buffering the
/// reference as a possible root: php-src never counted that handle, so
/// releasing it is no `GC_DELREF`.
#[inline]
pub fn release_duplicate(v: Value) {
    let quiet = match v.kind() {
        Kind::Reference(r) => {
            r.refcount() > 1
                && r.try_borrow().is_some_and(|x| {
                    x.ty_in(php_runtime::tymask::ARRAY | php_runtime::tymask::OBJECT)
                })
        }
        _ => false,
    };
    if quiet {
        let was = ref_roots::set_recording(false);
        v.release();
        ref_roots::set_recording(was);
    } else {
        v.release();
    }
}

/// `zend_gc_check_root_tmpvars` for one value: after a collection, the
/// collectable values held by the live temporaries and loop variables of
/// the running frames become possible roots again
/// (`gc_check_possible_root`, through a reference to its value). TMPVARs
/// are freed without a GC check (`zval_ptr_dtor_nogc`), so a root the run
/// found alive only through such a holder would otherwise leak once the
/// holder is released (`Zend/tests/gc/gc_047`).
pub(crate) fn root_live_value(v: &Value) {
    match v.kind() {
        Kind::Object(o) => root_live_obj(o),
        Kind::Array(a) => root_live_array(a),
        Kind::Reference(r) => match r.try_borrow().as_deref().map(Value::kind) {
            Some(Kind::Object(o)) => root_live_obj(o),
            Some(Kind::Array(_)) => ref_roots::check_possible_root(r),
            _ => {}
        },
        _ => {}
    }
}

/// `zend_gc_remove_root_tmpvars` for one value: before a collection, what the
/// live temporaries and loop variables hold leaves the buffer. (A reference
/// itself never is in php-src's.)
pub(crate) fn unroot_live_value(v: &Value) {
    match v.kind() {
        Kind::Object(o) => unroot_live_obj(o),
        Kind::Array(a) => ref_roots::unroot_array(a),
        _ => {}
    }
}

/// [`unroot_live_value`] of an object.
pub(crate) fn unroot_live_obj(o: &Obj) {
    if o.downcast_ref::<ObjectData>().is_some() {
        // SAFETY: an object of the VM's, as just found.
        unsafe { ref_roots::unroot_object(o) };
    }
}

/// [`root_live_value`] for an array held by a live temporary or a
/// `foreach` loop (`ZEND_LIVE_LOOP`): buffered whatever its count, as
/// `gc_check_possible_root` does, unless it is buffered already or
/// immutable.
pub(crate) fn root_live_array(a: &php_runtime::ZArray) {
    if a.gc_root_mark() == 0 {
        ref_roots::array_released(a);
    }
}

/// [`root_live_value`] for an object held by a live temporary.
pub(crate) fn root_live_obj(o: &Obj) {
    root_unless_rooted(o);
}

/// Buffers `o`, one handle of which is about to be released.
#[inline]
fn root_obj(o: &Obj) {
    // A count of 1 drops to zero: the object is freed, not a root. An
    // object in the buffer already (most releases: the `$this` or closure
    // of calls returning in a loop, the elements of released arrays)
    // changes nothing: its mark tells, without borrowing the state
    // (php-src's `gc_check_possible_root` tests `GC_INFO` on the object).
    if o.refcount() >= 2 {
        root_unless_rooted(o);
    }
}

/// `OBJ_RELEASE` of a count a handler took on an object it was handed
/// (`GC_ADDREF` ... `OBJ_RELEASE`, as `zend_std_compare_objects` does
/// around its comparison): the object stays referenced, so it becomes a
/// possible root unless it is buffered already.
pub(crate) fn released_held_obj(o: &Obj) {
    root_unless_rooted(o);
}

/// [`root_obj`] for an object that stays referenced, is not in the buffer and
/// can be (`gc_possible_root`).
///
/// # Safety
/// `o` is an object of the VM's ([`crate::object::data_unchecked`]), as
/// whoever read its mark knows.
#[inline(always)]
#[allow(clippy::inline_always)] // a call
pub(crate) unsafe fn root_shared_obj(o: &Obj) {
    // SAFETY: the caller's.
    unsafe { ref_roots::object_released(o) }
}

/// `a` was made to contain itself by value (`$t = &$a; $a[] = $t;`,
/// `ZArray::store_self_at`): a cycle of arrays alone. php-src finds it
/// through the array's root buffer entry (arrays are possible roots there);
/// here every run looks at the arrays registered by this call, and frees
/// those found unreachable by emptying them (`zend_hash_destroy` of a
/// garbage array whatever its count). Cold: call it where such an array
/// is made.
#[cold]
#[inline(never)]
pub fn self_array_created(a: &php_runtime::ZArray) {
    with_state(|s| {
        if s.self_arrays.len() >= s.self_arrays_prune_at {
            s.self_arrays.retain(php_runtime::WeakZArray::is_alive);
            s.self_arrays_prune_at = (s.self_arrays.len() * 2).max(16);
        }
        s.self_arrays.push(a.watch());
    });
}

/// The registered self-containing arrays still alive (pruning the others).
fn take_self_arrays(s: &mut GcState) -> Vec<php_runtime::ZArray> {
    s.self_arrays.retain(php_runtime::WeakZArray::is_alive);
    s.self_arrays_prune_at = (s.self_arrays.len() * 2).max(16);
    s.self_arrays
        .iter()
        .filter_map(php_runtime::WeakZArray::upgrade)
        .collect()
}

/// `OBJ_RELEASE(Z_OBJ(call->This))` after a native constructor called by
/// `new` (`ZEND_CALL_RELEASE_THIS`): the new object, still held by the
/// result of `new`, becomes a possible root. Call it before dropping the
/// call's handle.
pub(crate) fn released_ctor_this(o: &Obj) {
    root_obj(o);
}

/// Records the objects held by the variables of a frame being torn down
/// (`i_free_compiled_variables` → `gc_check_possible_root`), then the
/// handle the call held (`zend_leave_helper`): a closure's object
/// (`ZEND_CALL_CLOSURE`), or `$this` of `new` and of a method called on a
/// variable or a temporary (`ZEND_CALL_RELEASE_THIS`). `$this->m()`,
/// `parent::m()`/`self::m()` (same `$this` as `caller_this`, the calling
/// frame's) and calls made by internal code (`zend_call_function`) pass
/// `$this` without a reference of their own, so releasing it is no
/// possible root. Call it just before dropping a returning frame.
pub fn frame_released(f: &crate::vm::Frame, caller_this: Option<&Obj>) {
    cvs_released(f.slots.cvs());
    call_handle_released(f, caller_this);
}

/// The compiled variables' part of [`frame_released`]
/// (`i_free_compiled_variables`'s `gc_check_possible_root`, which php-src
/// reaches only for a refcounted value). Inline: a tag test per variable;
/// only an object, an array or a reference calls out ([`possible_root`]).
/// `possible_root` is not inlined, and calling it for every defined
/// variable cost a return ~10 instructions for each integer, float,
/// boolean, null or string it held (7.5 calls a return of a function of
/// eight variables).
#[inline(always)]
#[allow(clippy::inline_always)] // the loop of every returning frame with roots
pub(crate) fn cvs_released(cvs: &[crate::vm::CvSlot]) {
    for slot in cvs {
        if let Some(v) = slot.get() {
            if v.ty_in(
                php_runtime::tymask::OBJECT
                    | php_runtime::tymask::ARRAY
                    | php_runtime::tymask::REFERENCE,
            ) {
                possible_root(v);
            }
        }
    }
}

/// The call's own handle part of [`frame_released`]: a closure's object,
/// or `$this` unless the caller passed it without a reference of its own.
#[inline(always)]
#[allow(clippy::inline_always)] // two tests on every returning frame
pub(crate) fn call_handle_released(f: &crate::vm::Frame, caller_this: Option<&Obj>) {
    if let Some(c) = &f.closure() {
        root_obj(c);
    } else if let Some(this) = f.this_ref() {
        if !f.called_from_internal() && !caller_this.is_some_and(|t| Obj::ptr_eq(t, this)) {
            root_obj(this);
        }
    }
}

/// `gc_possible_root_when_full`, for a root about to take the first slot past
/// [`GcState::limit`] (no freed one is there to reuse): with `threshold - 1`
/// slots handed out it triggers a run, otherwise the buffer grows. The run
/// cannot happen inside the release (it may be in `Drop`): it is due at the next
/// safe point, over the roots buffered until now, not the new one.
fn note_when_full() {
    with_state(|s| {
        let next = ref_roots::first_unused() as usize;
        if next >= s.threshold && s.may_run() {
            run_due(s);
        } else if next >= s.buf_size {
            grow_buffer_to(s, next + 1);
        }
    });
}

/// The threshold is reached: the run is due.
#[cold]
#[inline(never)]
fn run_due(s: &mut GcState) {
    s.due = true;
    ref_roots::set_aside();
    WANT_RUN.with(|w| w.set(true));
    crate::interrupt::raise_safe_point();
}

/// Runs `f`, the growth of the root buffer, outside `memory_get_usage()`:
/// php-src allocates it persistently (`pemalloc` in `gc_init` and
/// `gc_grow_root_buffer`), so buffering roots never shows there. Otherwise the
/// first objects a script releases would move it once
/// (ext/openssl/tests/bug79881.phpt, Symfony's
/// `NativeSessionStorageTest::testCreatingManyInstancesDoesNotLeakMemory`).
fn persistent_scope(f: &mut dyn FnMut()) {
    php_memlimit::persistent(f);
}

/// `gc_adjust_threshold`: the base threshold rises after unproductive
/// automatic runs and falls back after productive ones; the next run then
/// waits for enough new roots to pay for the live nodes this one
/// traversed (GH-9993).
fn adjust_threshold(s: &mut GcState, count: i64) {
    let mut base = s.base_threshold;
    if count < THRESHOLD_TRIGGER || ref_roots::listed() as usize >= s.threshold {
        base = (base + THRESHOLD_STEP).min(THRESHOLD_MAX);
    } else if base > THRESHOLD_DEFAULT {
        base = base.saturating_sub(THRESHOLD_STEP).max(THRESHOLD_DEFAULT);
    }
    s.base_threshold = base;
    let live = s
        .visited
        .saturating_sub(usize::try_from(count).unwrap_or(0));
    let threshold = (live / THRESHOLD_COST_RATIO + FIRST_ROOT)
        .max(base)
        .min(THRESHOLD_MAX);
    grow_buffer_to(s, threshold);
    s.threshold = threshold;
}

/// `gc_grow_root_buffer_to`: doubles the buffer up to `GC_BUF_GROW_STEP`,
/// then grows it by whole steps, until it holds `min` roots.
fn grow_buffer_to(s: &mut GcState, min: usize) {
    let mut new = s.buf_size;
    if new >= min {
        return;
    }
    while new < min && new < BUF_GROW_STEP {
        new *= 2;
    }
    if new < min {
        new += (min - new).div_ceil(BUF_GROW_STEP) * BUF_GROW_STEP;
    }
    s.buf_size = new.min(MAX_BUF_SIZE);
}

/// Number of buffered possible roots (`num_roots`): while a run is on, not
/// those that are late for it, which php-src buffers after it.
#[must_use]
pub fn num_roots() -> usize {
    if running() {
        ref_roots::listed() as usize
    } else {
        ref_roots::len()
    }
}

/// Whether an automatic collection is due. The VM checks this at its
/// safe point after an instruction and then calls [`Vm::gc_safe_point`].
#[inline]
#[must_use]
pub fn wants_run() -> bool {
    WANT_RUN.try_with(Cell::get).unwrap_or(false)
}

/// Holds back a due automatic collection while the destructors already
/// queued run (in C they ran at their objects' release, before the roots
/// that made the collection due were buffered): whether one was due, for
/// [`release_due_run`].
pub(crate) fn hold_due_run() -> bool {
    WANT_RUN.try_with(|w| w.replace(false)).unwrap_or(false)
}

/// Undoes [`hold_due_run`]: a collection that was due is due again.
pub(crate) fn release_due_run(was_due: bool) {
    if was_due {
        WANT_RUN.with(|w| w.set(true));
        crate::interrupt::raise_safe_point();
    }
}

/// Resets the collector for a new request (`gc_reset`), with
/// `zend.enable_gc` as given.
pub(crate) fn request_startup(enable: bool) {
    forget_dtor_fiber();
    // Nothing stays marked as buffered into the next request.
    ref_roots::clear();
    with_state(|s| {
        s.enabled = false;
        s.protected = true;
        s.active = false;
        s.full = false;
        s.runs = 0;
        s.collected = 0;
        // The buffer and the base threshold outlive the request; the run
        // cost depends on the live graph of the request.
        s.threshold = s.base_threshold;
        s.visited = 0;
        s.self_arrays.clear();
        s.self_arrays_prune_at = 16;
        s.due = false;
        s.collector_time = Duration::ZERO;
        s.dtor_time = Duration::ZERO;
        s.free_time = Duration::ZERO;
    });
    WANT_RUN.with(|w| w.set(false));
    set_enabled(enable);
}

/// Starts `gc_status()['application_time']` at request startup, as
/// `gc_reset()` sets `GC_G(activated_at)` from `zend_activate()`; a worker
/// serving many requests would otherwise count from its first one.
pub(crate) fn mark_activated() {
    with_state(|s| s.activated_at = Instant::now());
}

/// Statistics reported by `gc_status()` (`zend_gc_status`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GcStatus {
    /// `running`.
    pub running: bool,
    /// `protected`.
    pub protected: bool,
    /// `full`.
    pub full: bool,
    /// `runs`.
    pub runs: u64,
    /// `collected`.
    pub collected: u64,
    /// `threshold`.
    pub threshold: usize,
    /// `buffer_size`.
    pub buffer_size: usize,
    /// `roots`.
    pub roots: usize,
    /// `application_time` (seconds).
    pub application_time: f64,
    /// `collector_time` (seconds).
    pub collector_time: f64,
    /// `destructor_time` (seconds).
    pub destructor_time: f64,
    /// `free_time` (seconds).
    pub free_time: f64,
}

/// `zend_gc_get_status`.
#[must_use]
pub fn status() -> GcStatus {
    let roots = num_roots();
    with_state(|s| GcStatus {
        running: s.active,
        protected: s.protected,
        full: s.full,
        runs: s.runs,
        collected: s.collected,
        threshold: s.threshold,
        buffer_size: s.buf_size,
        roots,
        application_time: s.activated_at.elapsed().as_secs_f64(),
        collector_time: s.collector_time.as_secs_f64(),
        destructor_time: s.dtor_time.as_secs_f64(),
        free_time: s.free_time.as_secs_f64(),
    })
    .unwrap_or(GcStatus {
        running: false,
        protected: true,
        full: false,
        runs: 0,
        collected: 0,
        threshold: THRESHOLD_DEFAULT,
        buffer_size: DEFAULT_BUF_SIZE,
        roots,
        application_time: 0.0,
        collector_time: 0.0,
        destructor_time: 0.0,
        free_time: 0.0,
    })
}

/// Registers the `gc_*` builtins, the `zend.enable_gc` modify handler and
/// the traversal of the engine's native object states.
pub(crate) fn register(vm: &mut Vm) {
    ref_roots::set_persistent_scope(Some(persistent_scope));
    ref_roots::set_notify(Some(note_when_full));
    builtins::register(vm);
    traverse::register_engine_traversals();
    let on = vm.ini.get_bool("zend.enable_gc");
    request_startup(on);
}

impl Vm {
    /// Runs a due automatic collection. The VM calls this at a safe point
    /// (between instructions) when [`wants_run`] is set.
    ///
    /// # Errors
    /// Propagates exceptions thrown by destructors of garbage objects.
    pub fn gc_safe_point(&mut self) -> VmResult<()> {
        WANT_RUN.with(|w| w.set(false));
        // The run looks at the roots set aside only: those buffered since are
        // late for it.
        let due = with_state(|s| std::mem::take(&mut s.due) && !s.active && s.enabled);
        if due != Some(true) {
            if !running() {
                ref_roots::add_late();
            }
            return Ok(());
        }
        ref_roots::run_starts();
        let r = self.gc_run();
        // `gc_possible_root_when_full`: the threshold is adjusted, then the
        // root that reached it is buffered.
        if let Ok(count) = r {
            with_state(|s| adjust_threshold(s, count));
        }
        ref_roots::add_late();
        r.map(|_| ())
    }

    /// `gc_collect_cycles()`: an explicit collection. Returns the number of
    /// freed objects and arrays.
    ///
    /// # Errors
    /// Propagates exceptions thrown by destructors of garbage objects.
    pub fn gc_collect_cycles(&mut self) -> VmResult<i64> {
        WANT_RUN.with(|w| w.set(false));
        if !running() {
            with_state(|s| s.due = false);
            ref_roots::add_late();
        }
        self.gc_run()
    }
}
