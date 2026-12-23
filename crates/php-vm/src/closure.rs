// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Closures (`Zend/zend_closures.c`): creation, binding, calling and the
//! `Closure` class; static variables.

use crate::builtins::classbuilder::ClassBuilder;
use crate::class::{cflags, Class, InternalKind};
use crate::func::{flags, Args, Builtin, Func, UserFunction};
use crate::object;
use crate::opcode::ParamInfo;
use crate::vm::{FrameKind, PendingCall, PlainClosure, Vm, VmResult};
use php_runtime::{ArrayKey, HashTable, Obj, PhpRef, Value, ZArray, ZStr};
use php_runtime::{Kind, Owned};
use std::cell::RefCell;
use std::rc::{Rc, Weak};

thread_local! {
    /// The functions whose statics hold the closure
    /// [`Vm::zend_make_closure`] made for them in this request.
    static CACHED_CLOSURES: RefCell<Vec<Weak<UserFunction>>> = const { RefCell::new(Vec::new()) };
}

/// The end of a request: the closures cached for their declarations are
/// dropped, as C's go with the request's run-time caches. A kept script's
/// functions are otherwise cleared when a later request first uses them,
/// and the closure would then give back a handle of that request's.
pub(crate) fn drop_cached_closures() {
    let cached = CACHED_CLOSURES.with(|c| std::mem::take(&mut *c.borrow_mut()));
    for f in cached.iter().filter_map(Weak::upgrade) {
        let st = std::mem::take(&mut *f.statics.borrow_mut());
        drop(st);
    }
}

/// Internal state of a `Closure` object.
#[derive(Debug, Clone)]
pub struct ClosureData {
    /// Captured `use` variables: (CV index, value; references for by-ref).
    pub vars: Vec<(u32, Value)>,
    /// Static variables of this closure object.
    pub statics: Rc<RefCell<Vec<Option<PhpRef>>>>,
    /// Bound `$this`.
    pub this: Option<Obj>,
    /// Class scope.
    pub scope: Option<Rc<Class>>,
    /// Called scope.
    pub called: Option<Rc<Class>>,
    /// The function.
    pub func: Func,
    /// Created by `Closure::fromCallable` / first-class callable syntax.
    pub fake: bool,
    /// `__call` target name for fake closures of magic methods.
    pub magic_name: Option<ZStr>,
    /// `ZEND_PARTIAL_OF_CLOSURE`: the partial application of a closure, the
    /// compiled variable of its first bound variable, that closure, which
    /// a rebinding rebinds with it (`do_closure_bind`).
    pub partial_inner: Option<u32>,
    /// `zend_closure.func` on C's ops: the closure's own copy of its
    /// function's op array, made at its first call there.
    pub zend: ZendClosureFunc,
}

impl ClosureData {
    /// Whether the closure holds no value its GC traversal would visit:
    /// no `$this`, no bound variables, no `static` variable set.
    pub(crate) fn holds_nothing(&self) -> bool {
        self.this.is_none()
            && self.vars.is_empty()
            && self
                .statics
                .try_borrow()
                .is_ok_and(|s| s.iter().all(Option::is_none))
    }
}

/// [`ClosureData::zend`]: empty until the closure is first called on C's
/// ops, and empty in a copy of the data (a new closure makes its own).
#[derive(Default)]
pub struct ZendClosureFunc(std::cell::OnceCell<Box<ClosureOpArray>>);

impl Clone for ZendClosureFunc {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl std::fmt::Debug for ZendClosureFunc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0.get().is_some() {
            "ZendClosureFunc(made)"
        } else {
            "ZendClosureFunc"
        })
    }
}

/// `zend_create_closure_ex`'s `memcpy(&closure->func, func,
/// sizeof(zend_op_array))`: a bitwise copy of the declaration's op array
/// that borrows its arrays (the declaration outlives the closure, which
/// holds it), with the closure's scope, its own run-time cache when that
/// scope is not the declaration's ("Runtime cache is scope-dependent"),
/// and the closure it belongs to (`ZEND_CLOSURE_OBJECT`).
pub struct ClosureOpArray {
    oa: std::mem::ManuallyDrop<crate::zend_execute::OpArray>,
    /// The copy's `scope_lc` is its own (not the declaration's).
    own_scope: bool,
    /// The copy's `cache` is its own.
    own_cache: bool,
    /// `EX(This)` of the closure's calls: its bound `$this`'s bits, or 0.
    this_word: u64,
    /// Its called scope's, when no `$this`.
    called_word: u64,
}

impl ClosureOpArray {
    /// The op array the closure's calls run.
    #[inline]
    pub(crate) fn op_array(&self) -> &crate::zend_execute::OpArray {
        &self.oa
    }

    /// `EX(This)` of a call: the bound object's bits, else the called
    /// scope's; and whether it is an object.
    #[inline]
    pub(crate) fn this_word(&self) -> (u64, bool) {
        if self.this_word != 0 {
            (self.this_word, true)
        } else {
            (self.called_word, false)
        }
    }
}

/// The call record of closure `o` on C's ops, once its first call there
/// made it (`None` before, and for any other object): no borrow count, no
/// callback; the record never changes once made.
///
/// # Safety
/// As [`object::internal_peek`].
#[inline]
pub(crate) unsafe fn zend_closure_cached(o: &Obj) -> Option<&ClosureOpArray> {
    // SAFETY: the caller's.
    let d = unsafe { object::internal_peek::<ClosureData>(o)? };
    d.zend.0.get().map(|b| &**b)
}

impl Drop for ClosureOpArray {
    fn drop(&mut self) {
        // SAFETY: only the fields the copy owns are released; the others
        // are the declaration's bits.
        unsafe {
            if self.own_scope {
                std::ptr::drop_in_place(&raw mut self.oa.scope_lc);
            }
            if self.own_cache {
                crate::zend_execute::note_run_time_cache_freed();
                std::ptr::drop_in_place(&raw mut self.oa.cache);
            }
        }
    }
}

/// What `zend_init_dynamic_call_object` pushes for a closure on C's ops:
/// its op array (`&closure->func`), and `EX(This)`: its bound `$this`'s
/// bits (not a reference: the closure holds it) or its called scope.
pub(crate) struct ZendClosureCall {
    pub oa: *const crate::zend_execute::OpArray,
    pub this: Option<u64>,
    pub called: u64,
}

/// Whether a call of closure `o` with `this` and `scope` is the closure's
/// own (its bound object and scope), which its copy on C's ops runs
/// (`Closure::call` gives another, its own copy in C).
pub(crate) fn closure_call_is_own(o: &Obj, this: Option<&Obj>, scope: Option<&Rc<Class>>) -> bool {
    object::internal::<ClosureData, _>(o, |d| {
        d.this.as_ref().map(crate::zend_execute::obj_word)
            == this.map(crate::zend_execute::obj_word)
            && d.scope.as_ref().map(Rc::as_ptr) == scope.map(Rc::as_ptr)
    })
    .unwrap_or(false)
}

/// The closure `o`'s call on C's ops, its op array copy made on the first:
/// `None` for one that is not a real closure of a user function whose
/// body is on C's ops (a fake or partial closure, a generator: the old
/// protocol's).
/// Zero-clone fast-path resolver for plain closures (`zend_call_known_function`
/// in `array_map`/`array_filter`/`array_reduce`/`array_find*`): returns
/// `(oa_ptr, this_word, has_this)` without cloning `Rc<UserFunction>`, `Obj`,
/// or `Rc<Class>` when `o` is a real closure whose op array takes no by-ref
/// args and has a plain call shape.
///
/// The caller must keep `o` alive for as long as the returned `*const OpArray`
/// is dereferenced.
pub(crate) fn closure_fast_call(
    o: &Obj,
) -> Option<(*const crate::zend_execute::OpArray, u64, bool)> {
    let data = object::data(o);
    if data.class.internal != crate::class::InternalKind::Closure {
        return None;
    }
    enum Res {
        Ready(*const crate::zend_execute::OpArray, u64, bool),
        NeedsInit,
        No,
    }
    let res = object::internal_ref::<ClosureData, _>(o, |d| {
        if d.fake || d.magic_name.is_some() {
            return Res::No;
        }
        let Func::User(uf) = &d.func else {
            return Res::No;
        };
        if uf.call_shape() <= crate::func::CallShape::NOT_PLAIN
            || uf.flags & flags::DEPRECATED != 0
            || uf.hook_prop.is_some()
        {
            return Res::No;
        }
        if let Some(copy) = d.zend.0.get() {
            if copy.oa.ref_args != 0 {
                return Res::No;
            }
            let oa: *const crate::zend_execute::OpArray = &raw const *copy.oa;
            let (this_word, has_this) = match &d.this {
                Some(t) => (crate::zend_execute::obj_word(t), true),
                None => (
                    d.called
                        .as_ref()
                        .map_or(0, crate::zend_execute::called_scope_word),
                    false,
                ),
            };
            Res::Ready(oa, this_word, has_this)
        } else {
            Res::NeedsInit
        }
    })?;
    match res {
        Res::Ready(oa, tw, ht) => Some((oa, tw, ht)),
        Res::No => None,
        Res::NeedsInit => {
            let cc = zend_closure_call(o)?;
            // SAFETY: `cc.oa` stays alive with `o`.
            if unsafe { (*cc.oa).ref_args != 0 } {
                return None;
            }
            Some((cc.oa, cc.this.unwrap_or(cc.called), cc.this.is_some()))
        }
    }
}

#[inline(always)]
#[allow(clippy::inline_always)] // INIT_DYNAMIC_CALL's fast path: a kind test and three loads
pub(crate) fn zend_closure_call(o: &Obj) -> Option<ZendClosureCall> {
    let data = object::data(o);
    if data.class.internal != crate::class::InternalKind::Closure {
        return None;
    }
    // The copy made by the first call (`&closure->func`), read in place.
    // SAFETY: the state is only read here, into words; nothing borrows it
    // mutably meanwhile.
    let d = unsafe { object::internal_ref_unguarded::<ClosureData>(data) }?;
    match d.zend.0.get() {
        Some(copy) => Some(ZendClosureCall {
            oa: &raw const *copy.oa,
            this: d.this.as_ref().map(crate::zend_execute::obj_word),
            called: d
                .called
                .as_ref()
                .map_or(0, crate::zend_execute::called_scope_word),
        }),
        None => zend_closure_call_first(o),
    }
}

/// [`zend_closure_call`] of a closure not called on C's ops before: its
/// function's op array copied for it (`zend_create_closure`'s
/// `closure->func`), unless it has none to copy.
#[cold]
#[inline(never)]
fn zend_closure_call_first(o: &Obj) -> Option<ZendClosureCall> {
    object::internal_ref::<ClosureData, _>(o, |d| {
        if let Some(copy) = d.zend.0.get() {
            let oa: *const crate::zend_execute::OpArray = &raw const *copy.oa;
            let this = d.this.as_ref().map(|t| crate::zend_execute::obj_word(t));
            let called = d
                .called
                .as_ref()
                .map_or(0, crate::zend_execute::called_scope_word);
            return Some(ZendClosureCall { oa, this, called });
        }
        if d.fake || d.magic_name.is_some() {
            return None;
        }
        let Func::User(u) = &d.func else { return None };
        // (A generator's closure too: its generator holds the closure,
        // `ZEND_GENERATOR_CREATE`.)
        let base = u.code.zend.get()?;
        // (The copy shares the declaration's run-time cache: this request's
        // before it is copied, or each closure's first call would clear it.)
        crate::zend_execute::fresh_run_time_cache(base);
        let scope_lc = d.scope.as_ref().map(|c| c.lc_name.as_bytes());
        let same_scope = scope_lc == base.scope_lc.as_deref();
        let mut made = Box::<ClosureOpArray>::new_uninit();
        // SAFETY: every field of the block is written before it is taken as
        // made. The op array is a bitwise copy (`memcpy`) whose borrowed
        // fields are never released (`ManuallyDrop`); the declaration's
        // lives as long as the closure's function, which the closure holds.
        // The fields the copy does not share are replaced without releasing
        // the declaration's (`ptr::write`).
        let made = unsafe {
            let p = made.as_mut_ptr();
            let oa = (&raw mut (*p).oa).cast::<crate::zend_execute::OpArray>();
            std::ptr::copy_nonoverlapping(&raw const **base, oa, 1);
            if !same_scope {
                (&raw mut (*oa).scope_lc).write(scope_lc.map(<[u8]>::to_vec));
                let cache: Box<[std::cell::Cell<u64>]> =
                    base.cache.iter().map(|_| std::cell::Cell::new(0)).collect();
                (&raw mut (*oa).cache).write(cache);
            }
            (&raw mut (*oa).statics_of).write(std::ptr::null());
            // (Its scope found again: it may not be the declaration's.)
            (&raw mut (*oa).scope_ptr).write(std::cell::Cell::new(0));
            (&raw mut (*oa).closure_data).write(std::ptr::from_ref(d));
            (&raw mut (*oa).closure_obj).write(crate::zend_execute::obj_word(o));
            (&raw mut (*p).own_scope).write(!same_scope);
            (&raw mut (*p).own_cache).write(!same_scope);
            (&raw mut (*p).this_word)
                .write(d.this.as_ref().map_or(0, crate::zend_execute::obj_word));
            (&raw mut (*p).called_word).write(
                d.called
                    .as_ref()
                    .map_or(0, crate::zend_execute::called_scope_word),
            );
            made.assume_init()
        };
        let _ = d.zend.0.set(made);
        let copy = d.zend.0.get()?;
        let oa: *const crate::zend_execute::OpArray = &raw const *copy.oa;
        let this = d.this.as_ref().map(|t| crate::zend_execute::obj_word(t));
        let called = d
            .called
            .as_ref()
            .map_or(0, crate::zend_execute::called_scope_word);
        Some(ZendClosureCall { oa, this, called })
    })
    .flatten()
}

/// A closure's static-variable store.
type StaticsStore = Rc<RefCell<Vec<Option<PhpRef>>>>;

thread_local! {
    /// The static-variable store of every closure that never writes one: a
    /// real closure whose function declares no static variables, and any
    /// fake closure (`Closure::fromCallable`, `f(...)`), which keeps using
    /// its function's. Only `ZEND_BIND_STATIC` writes a closure's store,
    /// through the frame ([`Vm::bind_closure_vars`] attaches it only when
    /// the function has static variables), so this one stays empty, and
    /// creating such a closure allocates no store of its own (php-src's
    /// `zend_create_closure` has none without `static_variables`).
    static NO_STATICS: StaticsStore = Rc::new(RefCell::new(Vec::new()));
}

/// Whether `func` is user code declaring static variables (`static $x`).
#[inline]
fn has_statics(func: &Func) -> bool {
    matches!(func, Func::User(u) if u.code.num_statics != 0)
}

/// The static-variable store of a new closure of `func`: `slots` in a
/// store of its own when it is a real closure of a function with static
/// variables, else the shared empty one ([`NO_STATICS`]).
fn closure_statics(func: &Func, fake: bool, slots: Vec<Option<PhpRef>>) -> StaticsStore {
    if !fake && has_statics(func) {
        Rc::new(RefCell::new(slots))
    } else {
        NO_STATICS.with(Rc::clone)
    }
}

/// A real closure's static variables as a new closure of it starts with
/// them (`zend_create_closure` duplicates `static_variables` with
/// `zend_array_dup`): a reference only the store holds is copied into one
/// of its own (`zend_array_dup_element` unwraps a reference of count 1),
/// one held elsewhere too (bound in a running call of the closure, or
/// shared with another copy already) stays shared. Empty for a fake
/// closure or a function without static variables.
fn statics_snapshot(d: &ClosureData) -> Vec<Option<PhpRef>> {
    if !d.fake && has_statics(&d.func) {
        d.statics
            .borrow()
            .iter()
            .map(|s| {
                s.as_ref().map(|r| {
                    if r.refcount() > 1 {
                        r.clone()
                    } else {
                        PhpRef::new(r.get())
                    }
                })
            })
            .collect()
    } else {
        Vec::new()
    }
}

/// The data of a `clone` of a closure (`zend_closure_clone`, which makes
/// the new closure with `zend_create_closure_ex`): its own copy of the
/// static variables, not the original's store.
pub(crate) fn cloned_closure_data(d: &ClosureData) -> ClosureData {
    let mut c = d.clone();
    if !d.fake && has_statics(&d.func) {
        c.statics = closure_statics(&d.func, false, statics_snapshot(d));
    }
    c
}

/// Allocates the shared empty static-variable store at startup (the
/// `Closure` class registration), so that it is not counted against the
/// first request's memory usage when its first closure is created.
fn init_no_statics() {
    NO_STATICS.with(|_| ());
}

impl Vm {
    /// The `Closure` class (`zend_ce_closure`), looked up by its
    /// lowercase name without building a key.
    pub(crate) fn closure_class(&self) -> Option<Rc<Class>> {
        self.closure_cls
            .clone()
            .or_else(|| self.classes.get(&b"closure"[..]).cloned())
    }

    fn new_closure_object(&mut self, data: ClosureData) -> Obj {
        if self.closure_cls.is_none() {
            self.closure_cls = self.classes.get(&b"closure"[..]).cloned();
        }
        let cls = self.closure_class().expect("Closure class");
        object::new_native_object(cls, data, true)
    }

    /// [`new_closure_object`](Self::new_closure_object) for an object that
    /// stays out of the object store (handle 0,
    /// [`object::oflags::UNREGISTERED`]): C PHP's `Closure::call` fake
    /// closure, an `emalloc`'d `zend_closure` never put in the store
    /// (`zend_closures.c`), so its handle is invisible to `spl_object_id`
    /// and to the free lists.
    fn new_unregistered_closure_object(&mut self, data: ClosureData) -> Obj {
        if self.closure_cls.is_none() {
            self.closure_cls = self.classes.get(&b"closure"[..]).cloned();
        }
        let cls = self.closure_class().expect("Closure class");
        object::new_unregistered_native_object(cls, data, true)
    }

    /// `zend_create_closure` for `ZEND_DECLARE_LAMBDA_FUNCTION` on C's ops:
    /// the closure of declaration `f` with the declaring frame's `$this`
    /// (unless static), scope and called scope, its bound variables to come
    /// (`ZEND_BIND_LEXICAL`). With `cache` (a static closure with nothing
    /// bound, in a function), the one made for the same called scope is
    /// reused, as the cache slot pair keeps it.
    pub(crate) fn zend_make_closure(
        &mut self,
        f: &Rc<UserFunction>,
        this: Option<Obj>,
        scope: Option<Rc<Class>>,
        called: Option<Rc<Class>>,
        cache: bool,
    ) -> Obj {
        let is_static = f.flags & flags::STATIC != 0;
        let this = if is_static { None } else { this };
        let cacheable = cache && f.code.num_statics == 0;
        if cacheable {
            let cached = f.statics.borrow().first().cloned().flatten();
            if let Some(r) = cached {
                if let Owned::Object(o) = r.get().into_owned() {
                    let same = object::internal::<ClosureData, _>(&o, |d| {
                        same_class(d.called.as_ref(), called.as_ref())
                    });
                    if same == Some(true) {
                        return o;
                    }
                }
            }
        }
        let func = Func::User(f.clone());
        let data = ClosureData {
            statics: closure_statics(&func, false, Vec::new()),
            func,
            this,
            scope,
            called,
            vars: Vec::new(),
            fake: false,
            magic_name: None,
            partial_inner: None,
            zend: ZendClosureFunc::default(),
        };
        let o = self.new_closure_object(data);
        if cacheable {
            f.code.mark_used();
            let mut st = f.statics.borrow_mut();
            if st.is_empty() {
                st.push(Some(PhpRef::new(Value::Object(o.clone()))));
                CACHED_CLOSURES.with(|c| c.borrow_mut().push(Rc::downgrade(f)));
            }
        }
        o
    }

    /// `zend_create_partial_closure`: the closure of a partial application's
    /// generated function `f` (`zend_create_closure_ex` with `ZEND_PARTIAL`,
    /// not fake), bound to `this` unless the function is static, with the
    /// scope and called scope given; an object without a scope gets the
    /// dummy scope `Closure`. `partial_of_closure` (`ZEND_PARTIAL_OF_CLOSURE`):
    /// the partial application of a closure, whose first bound variable is
    /// that closure, rebound with it (`do_closure_bind`). Its bound
    /// variables are bound next ([`Vm::zend_closure_bind_var`]).
    pub(crate) fn zend_create_partial_closure(
        &mut self,
        f: &Rc<UserFunction>,
        scope: Option<Rc<Class>>,
        called: Option<Rc<Class>>,
        this: Option<Obj>,
        partial_of_closure: bool,
    ) -> Obj {
        let this = if f.flags & flags::STATIC != 0 {
            None
        } else {
            this
        };
        // "use dummy scope if we're binding an object without specifying a
        // scope".
        let scope = match scope {
            None if this.is_some() => self.closure_class(),
            s => s,
        };
        let func = Func::User(f.clone());
        let data = ClosureData {
            statics: closure_statics(&func, false, Vec::new()),
            func,
            this,
            scope,
            called,
            vars: Vec::new(),
            fake: false,
            magic_name: None,
            partial_inner: if partial_of_closure {
                f.uses.first().map(|u| u.cv)
            } else {
                None
            },
            zend: ZendClosureFunc::default(),
        };
        self.new_closure_object(data)
    }

    /// `zend_closure_bind_var_ex`: bound variable `idx` (its position among
    /// the declaration's) of closure `o` set to `v`.
    pub(crate) fn zend_closure_bind_var(o: &Obj, idx: usize, v: Value) {
        let _ = object::internal::<ClosureData, _>(o, |d| {
            if let Func::User(uf) = &d.func {
                if let Some(u) = uf.uses.get(idx) {
                    d.vars.push((u.cv, v));
                }
            }
        });
    }

    /// `zend_closure_from_frame`: the closure of a pending call. A
    /// closure's call is the closure itself (`ZEND_CALL_CLOSURE`), as is
    /// `Closure::__invoke`'s trampoline its object; any other call a new
    /// fake closure of its function, bound to the call's `$this`, scope
    /// and called scope.
    pub(crate) fn closure_from_call(&mut self, call: PendingCall) -> Value {
        // (`$closure->__invoke(...)` too, a fake closure's.)
        if let Some(c) = call.invoked().or(call.closure.as_ref()) {
            return Value::Object(c.clone());
        }
        if let Some(t) = &call.this {
            if is_invoke_trampoline(&call) && object::has_internal::<ClosureData>(t) {
                return Value::Object(t.clone());
            }
        }
        self.fake_closure(call)
    }

    /// [`Self::closure_from_call`] for callers that return a `VmResult`.
    #[allow(clippy::unnecessary_wraps)] // fallible signature expected by its callers
    pub(crate) fn make_closure_from_call(&mut self, call: PendingCall) -> VmResult<Value> {
        Ok(self.closure_from_call(call))
    }

    /// `ZEND_CALLABLE_CONVERT` of a function called by name (its op has a
    /// cache slot): the function's closure, made once a request and shared
    /// (`EG(callable_convert_cache)`, keyed by the function). The second
    /// value says whether the request's cache holds the closure, which a
    /// call site may then remember without a reference of its own.
    pub(crate) fn callable_convert_cached(&mut self, call: PendingCall) -> (Value, bool) {
        let cacheable = call.this.is_none()
            && call.scope.is_none()
            && call.called.is_none()
            && call.closure.is_none()
            && call.magic_name().is_none()
            && !matches!(&call.func, Func::User(u) if u.is_closure());
        let cls = if cacheable {
            self.closure_class()
        } else {
            None
        };
        let Some(cls) = cls else {
            return (self.closure_from_call(call), false);
        };
        let key = ZStr::from(format!(
            "\0fcc\0{}",
            call.func.name().to_string_lossy().to_ascii_lowercase()
        ));
        if let Some(v) = cls.enum_cases.borrow().get(&key) {
            return (v.clone(), true);
        }
        let v = self.fake_closure(call);
        // The `Closure` class is never an enum: its case map serves as the
        // per-request cache.
        cls.enum_cases.borrow_mut().insert(key, v.clone());
        (v, true)
    }

    /// `zend_create_fake_closure` from a resolved call.
    pub(crate) fn fake_closure(&mut self, call: PendingCall) -> Value {
        let data = ClosureData {
            statics: closure_statics(&call.func, true, Vec::new()),
            func: call.func,
            this: call.this,
            scope: call.scope,
            called: call.called,
            vars: Vec::new(),
            fake: true,
            magic_name: call.extra.and_then(|e| e.magic_name),
            partial_inner: None,
            zend: ZendClosureFunc::default(),
        };
        Value::Object(self.new_closure_object(data))
    }

    /// `Z_PARAM_FUNC` for a callable kept past the call that received it
    /// (`zend_fcall_info_cache`): resolves `v` once in the calling user
    /// frame's scope, raising the `self`/`parent`/`static` deprecations
    /// there, and returns a value that calls the resolved function from
    /// any context. Plain function names and `Closure` objects are
    /// returned as they are; other callables become a fake closure bound to
    /// the resolved scope, `$this` and called class. `Ok(Err(reason))` when
    /// `v` is not callable.
    pub fn resolve_callable_value(&mut self, v: &Value) -> VmResult<Result<Value, String>> {
        let call = match self.zend_is_callable(v, false)? {
            Ok(call) => call,
            Err(reason) => return Ok(Err(reason)),
        };
        // `[$closure, '__invoke']` needs no scope: kept, so that the call is
        // made through `Closure::__invoke`.
        if let Some(c) = call.invoked() {
            return Ok(Ok(Value::Array(php_runtime::ZArray::from_values([
                Value::Object(c.clone()),
                Value::Str(ZStr::from("__invoke")),
            ]))));
        }
        Ok(Ok(match v.deref().into_owned() {
            Owned::Str(s) if !s.as_bytes().windows(2).any(|w| w == b"::") => v.deref(),
            Owned::Object(o) if object::has_internal::<ClosureData>(&o) => Value::Object(o),
            _ => self.fake_closure(call),
        }))
    }

    /// `Closure::fromCallable()`.
    pub(crate) fn closure_from_callable_value(&mut self, v: &Value) -> VmResult<Value> {
        if let Some(a) = v.as_array() {
            let (t0, t1) = (
                a.get(&ArrayKey::Int(0)).map(Value::deref),
                a.get(&ArrayKey::Int(1)).map(Value::deref),
            );
            if let (Some(Kind::Object(o)), Some(Kind::Str(m))) =
                (t0.as_ref().map(Value::kind), t1.as_ref().map(Value::kind))
            {
                if a.len() == 2
                    && m.eq_ignore_ascii_case(b"__invoke")
                    && object::has_internal::<ClosureData>(o)
                {
                    return Ok(Value::Object(o.clone()));
                }
            }
        }
        match self.zend_is_callable(v, false)? {
            Ok(call) => Ok(self.fake_closure(call)),
            Err(err) => Err(self.make_throw(
                "TypeError",
                &format!("Failed to create closure from callable: {err}"),
            )),
        }
    }

    /// Fast-path pending call for invoking a `Closure` wrapping a `UserFunction`.
    /// Avoids generic dynamic method lookups (`__invoke`) and dispatches directly
    /// to the internal user function.
    #[allow(clippy::unused_self)]
    pub(crate) fn closure_user_call(&self, o: &Obj) -> Option<PendingCall> {
        if object::class_of(o).lc_name.as_bytes() != b"closure" {
            return None;
        }
        object::internal::<ClosureData, _>(o, |d| {
            if !matches!(&d.func, Func::User(_)) {
                return None;
            }
            Some(PendingCall {
                this: d.this.clone(),
                scope: d.scope.clone(),
                called: d.called.clone(),
                closure: if d.fake { None } else { Some(o.clone()) },
                extra: crate::vm::PendingCallExtra::magic_opt(d.magic_name.clone()),
                ..PendingCall::new(d.func.clone())
            })
        })
        .flatten()
    }

    /// [`Vm::closure_user_call`]'s handles for a closure of a plain user
    /// function (by-reference parameters allowed, not a generator, no
    /// statics, no variadic),
    /// the one [`Vm::call_plain`] calls; `None` for anything else.
    pub(crate) fn closure_plain_call(&self, o: &Obj) -> Option<PlainClosure> {
        if object::class_of(o).lc_name.as_bytes() != b"closure" {
            return None;
        }
        let mut plain = object::internal::<ClosureData, _>(o, |d| {
            let Func::User(uf) = &d.func else {
                return None;
            };
            if d.magic_name.is_some()
                || (uf.call_shape() <= crate::func::CallShape::NOT_PLAIN && !uf.plain_but_by_ref())
            {
                return None;
            }
            Some(PlainClosure {
                uf: Rc::clone(uf),
                this: d.this.clone(),
                scope: d.scope.clone(),
                called: d.called.clone(),
                closure: if d.fake { None } else { Some(o.clone()) },
                fast_oa: std::ptr::null(),
                fast_this_word: 0,
                fast_has_this: false,
            })
        })
        .flatten()?;
        if plain.uf.flags & flags::DEPRECATED == 0 && plain.uf.hook_prop.is_none() {
            if let Some(c) = &plain.closure {
                if closure_call_is_own(c, plain.this.as_ref(), plain.scope.as_ref()) {
                    // (By-reference parameters too: `Vm::call_plain` takes
                    // this way only when each gets a reference.)
                    if let Some(cc) = zend_closure_call(c) {
                        plain.fast_oa = cc.oa;
                        plain.fast_this_word = cc.this.unwrap_or(cc.called);
                        plain.fast_has_this = cc.this.is_some();
                    }
                }
            } else if let Some(oa) = plain.uf.zend_op_array() {
                plain.fast_oa = std::ptr::from_ref(oa);
                if let Some(t) = &plain.this {
                    plain.fast_this_word = crate::zend_execute::obj_word(t);
                    plain.fast_has_this = true;
                } else if oa.scope_lc.is_some() {
                    plain.fast_this_word = plain
                        .called
                        .as_ref()
                        .map_or(0, crate::zend_execute::called_scope_word);
                }
            }
        }
        Some(plain)
    }

    /// The closure data of a `Closure` object.
    #[allow(clippy::unused_self)] // method-style API used across the VM
    pub(crate) fn closure_data(&self, o: &Obj) -> Option<ClosureData> {
        object::internal::<ClosureData, _>(o, |d| d.clone())
    }

    /// The call of `v` when it is a closure, which needs no check.
    #[must_use]
    pub fn closure_value_call(&self, v: &Value) -> Option<PendingCall> {
        match v.kind() {
            php_runtime::Kind::Object(o) => self.closure_call(o),
            _ => None,
        }
    }

    /// A pending call for invoking a closure object. Built from a borrow of
    /// the closure's data: a copy would clone the bound variables and
    /// release the clones afterwards, which php-src never does here (a
    /// released reference handle would be buffered as a GC possible root).
    #[allow(clippy::unused_self)] // method-style API used across the VM
    pub(crate) fn closure_call(&self, o: &Obj) -> Option<PendingCall> {
        if object::class_of(o).lc_name.as_bytes() != b"closure" {
            return None;
        }
        object::internal::<ClosureData, _>(o, |d| PendingCall {
            this: d.this.clone(),
            scope: d.scope.clone(),
            called: d.called.clone(),
            closure: if d.fake { None } else { Some(o.clone()) },
            extra: crate::vm::PendingCallExtra::magic_opt(d.magic_name.clone()),
            ..PendingCall::new(d.func.clone())
        })
    }

    /// `$closure->__invoke(...)` (`zend_get_closure_invoke_method`): a
    /// `Closure::__invoke` trampoline with the closure's parameters.
    pub(crate) fn closure_method_call(&self, o: &Obj, lc: &[u8]) -> Option<PendingCall> {
        if lc != b"__invoke" {
            return None;
        }
        if let Some(mut c) = self.closure_user_call(o) {
            c.set_invoked(o);
            return Some(c);
        }
        let d = self.closure_data(o)?;
        let mut params: Vec<ParamInfo> = d
            .func
            .params()
            .iter()
            .map(|p| ParamInfo {
                ty: None,
                has_default: true,
                ..p.clone()
            })
            .collect();
        if !d.func.is_variadic() {
            params.push(ParamInfo {
                name: ZStr::from("args"),
                by_ref: false,
                variadic: true,
                ty: None,
                has_default: true,
                default_text: None,
                promote: 0,
                sensitive: false,
                default_expr: None,
                doc_comment: None,
                attributes: Vec::new(),
            });
        }
        let tramp = Builtin::new(
            ZStr::from("__invoke"),
            crate::func::Signature {
                defaults: vec![Value::UNDEF; params.len()],
                params,
                required: 0,
                return_type: None,
            },
            flags::PUBLIC | flags::VARIADIC | flags::CLOSURE | (d.func.flags() & flags::RETURN_REF),
            closure_invoke,
        );
        let cls = self.closure_class();
        Some(PendingCall {
            this: Some(o.clone()),
            scope: cls.clone(),
            called: cls,
            closure: Some(o.clone()),
            extra: crate::vm::PendingCallExtra::magic(ZStr::from("__invoke")),
            ..PendingCall::new(Func::Builtin(Rc::new(tramp)))
        })
    }

    /// Binds captured variables and statics into the new frame at index
    /// `frame` of the frame stack.
    ///
    /// The closure's data is read through a shared borrow found from the
    /// object's header once (it is only read here), not through
    /// `object::internal`'s second lookup and mutable borrow: this runs on
    /// every call of a closure.
    ///
    /// The static-variable store is attached only when the function
    /// declares static variables: without them no op reads it
    /// ([`Vm::static_slot`], [`Vm::static_init`]), and a frame left without
    /// one returns without `Frame::clear_rare_handles` (an out-of-line call
    /// and a reference-count round trip per call). Inlined into the call
    /// paths (`push_simple_ucall`, `push_user_call`).
    #[inline]
    pub(crate) fn bind_closure_vars(&mut self, frame: usize, c: &Obj) {
        let Some(f) = self.frames.get_mut(frame) else {
            return;
        };
        let _ = object::internal_ref::<ClosureData, _>(c, |d| {
            if f.this().is_none() && d.this.is_some() {
                f.this_mut().clone_from(&d.this);
            }
            if f.scope().is_none() && d.scope.is_some() {
                f.scope_mut().clone_from(&d.scope);
            }
            if f.called().is_none() && d.called.is_some() {
                f.called_mut().clone_from(&d.called);
            }
            if f.magic_name().is_none() && d.magic_name.is_some() {
                f.magic_name_mut().clone_from(&d.magic_name);
            }
            for (cv, v) in &d.vars {
                if let Some(slot) = f.slots.cvs_mut().get_mut(*cv as usize) {
                    slot.set(Some(v.clone()));
                }
            }
            if has_statics(&d.func) {
                *f.statics_mut() = Some(d.statics.clone());
            }
        });
    }

    /// `zend_valid_closure_binding`: whether `d` may be rebound to
    /// `new_this`/`scope`; emits the warning and returns `false` otherwise.
    fn valid_closure_binding(
        &mut self,
        d: &ClosureData,
        new_this: Option<&Obj>,
        scope: Option<&Rc<Class>>,
    ) -> VmResult<bool> {
        let fflags = d.func.flags();
        let is_fake = d.fake || d.func.name().as_bytes().starts_with(b"{closure:pfa:");
        let func_scope = d.scope.as_ref();
        if let Some(t) = new_this {
            if fflags & flags::STATIC != 0 {
                self.warning(
                    "Cannot bind an instance to a static closure, this will be an error in PHP 9",
                )?;
                return Ok(false);
            }
            if is_fake {
                if let Some(fs) = func_scope {
                    if !object::class_of(t).is_subclass_of(fs) {
                        let msg = format!(
                            "Cannot bind method {}::{}() to object of class {}, this will be an error in PHP 9",
                            object::display_name(&fs.name),
                            fake_function_name(d),
                            object::display_name(&object::class_of(t).name)
                        );
                        self.warning(&msg)?;
                        return Ok(false);
                    }
                }
            }
        } else if is_fake && func_scope.is_some() && fflags & flags::STATIC == 0 {
            self.warning("Cannot unbind $this of method, this will be an error in PHP 9")?;
            return Ok(false);
        } else if !is_fake && d.this.is_some() && uses_this(&d.func) {
            self.warning(
                "Cannot unbind $this of closure using $this, this will be an error in PHP 9",
            )?;
            return Ok(false);
        }
        if let Some(s) = scope {
            if s.flags & cflags::INTERNAL != 0 && !same_class(Some(s), func_scope) {
                self.warning(&format!(
                    "Cannot bind closure to scope of internal class {}, this will be an error in PHP 9",
                    s.name
                ))?;
                return Ok(false);
            }
        }
        if is_fake && !same_class(scope, func_scope) {
            self.warning(if func_scope.is_none() {
                "Cannot rebind scope of closure created from function, this will be an error in PHP 9"
            } else {
                "Cannot rebind scope of closure created from method, this will be an error in PHP 9"
            })?;
            return Ok(false);
        }
        Ok(true)
    }

    /// `zend_create_closure_ex` for a rebinding: a new closure object over
    /// the same function with the given scope/called scope/`$this`.
    fn rebound_closure(
        &mut self,
        d: &ClosureData,
        scope: Option<Rc<Class>>,
        called: Option<Rc<Class>>,
        this: Option<Obj>,
    ) -> ClosureData {
        let mut scope = scope;
        let mut this = this;
        if scope.is_none() && this.is_some() {
            // Dummy scope when binding an object without a scope.
            scope = self.closure_class();
        }
        if matches!(d.func, Func::Builtin(_)) && d.scope.is_none() {
            // Free internal functions have no meaningful scope or $this.
            scope = None;
            this = None;
        }
        if scope.is_none() || d.func.flags() & flags::STATIC != 0 {
            this = None;
        }
        // Real closures get a snapshot of the static variables; fake ones
        // keep sharing the function's.
        let statics = statics_snapshot(d);
        let mut vars = d.vars.clone();
        if let Some(inner_cv) = d.partial_inner {
            if let Some((_, inner)) = vars.iter_mut().find(|(cv, _)| *cv == inner_cv) {
                if let Some(inner_data) = inner.as_object().and_then(|o| self.closure_data(o)) {
                    let rebound = self.rebound_closure(
                        &inner_data,
                        inner_data.scope.clone(),
                        called.clone(),
                        this.clone(),
                    );
                    *inner = Value::Object(self.new_closure_object(rebound));
                }
            }
        }
        ClosureData {
            statics: closure_statics(&d.func, d.fake, statics),
            func: d.func.clone(),
            this,
            scope,
            called,
            vars,
            fake: d.fake,
            magic_name: d.magic_name.clone(),
            partial_inner: d.partial_inner,
            zend: ZendClosureFunc::default(),
        }
    }

    /// `do_closure_bind` (`Closure::bind` / `Closure::bindTo`).
    fn bind_closure(
        &mut self,
        c: &Obj,
        new_this: Option<Obj>,
        new_scope: &Value,
    ) -> VmResult<Value> {
        let Some(d) = self.closure_data(c) else {
            return Ok(Value::Null);
        };
        let scope: Option<Rc<Class>> = match new_scope.kind() {
            Kind::Object(o) => Some(object::class_of(o).clone()),
            Kind::Undef | Kind::Null => None,
            Kind::Str(s) if s.as_bytes() == b"static" => d.scope.clone(),
            _ => {
                let s = self.to_zstr(new_scope)?;
                let Some(c) = self.lookup_class(&s)? else {
                    self.warning(&format!(
                        "Class \"{}\" not found",
                        crate::errors::diag(s.as_bytes())
                    ))?;
                    return Ok(Value::Null);
                };
                Some(c)
            }
        };
        if !self.valid_closure_binding(&d, new_this.as_ref(), scope.as_ref())? {
            return Ok(Value::Null);
        }
        let called = match &new_this {
            Some(t) => Some(object::class_of(t).clone()),
            None => scope.clone(),
        };
        let nd = self.rebound_closure(&d, scope, called, new_this);
        Ok(Value::Object(self.new_closure_object(nd)))
    }
}

/// Whether a pending call is the `Closure::__invoke` trampoline.
fn is_invoke_trampoline(call: &PendingCall) -> bool {
    matches!(&call.func, Func::Builtin(b) if b.name.as_bytes() == b"__invoke")
        && call
            .scope
            .as_ref()
            .is_some_and(|s| s.lc_name.as_bytes() == b"closure")
}

/// Whether two optional classes are the same class.
fn same_class(a: Option<&Rc<Class>>, b: Option<&Rc<Class>>) -> bool {
    match (a, b) {
        (Some(x), Some(y)) => Rc::ptr_eq(x, y),
        (None, None) => true,
        _ => false,
    }
}

/// `ZEND_ACC_USES_THIS`: whether a user function reads `$this`.
fn uses_this(f: &Func) -> bool {
    let Func::User(u) = f else { return false };
    if let Some(oa) = u.code.zend.get() {
        use crate::zend_op::{op, IS_UNUSED};
        return oa.block.ops().iter().any(|o| {
            matches!(o.opcode, op::FETCH_THIS | op::ISSET_ISEMPTY_THIS)
                || (o.op1_type == IS_UNUSED
                    && matches!(
                        o.opcode,
                        op::INIT_METHOD_CALL
                            | op::FETCH_OBJ_R
                            | op::FETCH_OBJ_W
                            | op::FETCH_OBJ_RW
                            | op::FETCH_OBJ_IS
                            | op::FETCH_OBJ_UNSET
                            | op::FETCH_OBJ_FUNC_ARG
                            | op::ASSIGN_OBJ
                            | op::ASSIGN_OBJ_OP
                            | op::ASSIGN_OBJ_REF
                            | op::PRE_INC_OBJ
                            | op::PRE_DEC_OBJ
                            | op::POST_INC_OBJ
                            | op::POST_DEC_OBJ
                            | op::UNSET_OBJ
                            | op::ISSET_ISEMPTY_PROP_OBJ
                    ))
        });
    }
    false
}

/// The function name of a fake closure (`__call` targets use the called
/// method name).
fn fake_function_name(d: &ClosureData) -> String {
    match &d.magic_name {
        Some(m) => m.to_string_lossy(),
        None => d.func.name().to_string_lossy(),
    }
}

/// The name of a closure as reported by `is_callable()` and debug output:
/// `Class::method` for fake closures of methods, else the function name.
pub(crate) fn closure_callable_name(d: &ClosureData) -> String {
    let name = fake_function_name(d);
    match (&d.scope, d.fake) {
        (Some(s), true) => format!("{}::{name}", object::display_name(&s.name)),
        _ => name,
    }
}

fn scope_arg(a: &Args, n: usize) -> Value {
    if a.has(n) {
        a.at(n)
    } else {
        Value::Str(ZStr::from("static"))
    }
}

fn closure_bind(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let Owned::Object(c) = a.at(0).into_owned() else {
        return Ok(Value::Null);
    };
    let this = match a.at(1).into_owned() {
        Owned::Object(o) => Some(o),
        _ => None,
    };
    vm.bind_closure(&c, this, &scope_arg(a, 2))
}

fn closure_bind_to(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let c = a.this_obj();
    let this = match a.at(0).into_owned() {
        Owned::Object(o) => Some(o),
        _ => None,
    };
    vm.bind_closure(&c, this, &scope_arg(a, 1))
}

fn closure_call_method(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let c = a.this_obj();
    let Some(d) = vm.closure_data(&c) else {
        return Ok(Value::Null);
    };
    let Owned::Object(this) = a.at(0).into_owned() else {
        return Ok(Value::Null);
    };
    let cls = object::class_of(&this).clone();
    if !vm.valid_closure_binding(&d, Some(&this), Some(&cls))? {
        return Ok(Value::Null);
    }
    let args: Vec<Value> = a.values.iter().skip(1).cloned().collect();
    // (`zend_closure_call_magic`'s on-stack fake closure is a closure
    // object bound to `$this` here: C's ops run a closure's own binding.)
    // The call shares the static variables of the closure. Unregistered
    // (handle 0), like C's `emalloc`'d fake closure: `spl_object_id` of
    // the argument objects does not see it.
    let tmp = ClosureData {
        scope: Some(cls.clone()),
        called: Some(cls),
        this: Some(this),
        ..d
    };
    let tmp = vm.new_unregistered_closure_object(tmp);
    let named = std::mem::take(&mut a.named);
    let r = vm.call_value_named(&Value::Object(tmp), args, named)?;
    Ok(r.deref())
}

fn closure_from_callable(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let v = a.at(0);
    if let Some(o) = v.as_object() {
        if object::has_internal::<ClosureData>(o) {
            return Ok(v);
        }
    }
    vm.closure_from_callable_value(&v)
}

fn closure_get_current(vm: &mut Vm, _a: &mut Args) -> VmResult<Value> {
    // `EX(prev_execute_data)` on C's ops: the calling frame, a closure's
    // when it runs the closure's own copy of its op array
    // (`ZEND_ACC_CLOSURE` without `ZEND_ACC_FAKE_CLOSURE`).
    if let Some(c) = crate::zend_execute::zend_calling_closure(vm, b"getCurrent") {
        return Ok(Value::Object(c));
    }
    // The frame below this builtin's own frame.
    let n = vm.frames.len();
    let cur = n
        .checked_sub(2)
        .and_then(|i| vm.frames.get(i))
        .filter(|f| f.kind() == FrameKind::Function)
        .and_then(|f| f.closure().clone());
    match cur {
        Some(c) => Ok(Value::Object(c)),
        None => Err(vm.make_throw("Error", "Current function is not a closure")),
    }
}

/// The `Closure::__invoke` trampoline: forwards to the closure.
fn closure_invoke(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let c = a.this_obj();
    let params: Vec<(bool, ZStr)> = a
        .func
        .as_ref()
        .map(|b| {
            b.params
                .iter()
                .map(|p| (p.by_ref, p.name.clone()))
                .collect()
        })
        .unwrap_or_default();
    // `zend_handle_undef_args()` on the trampoline: it copies the arginfo of
    // an internal closure function, so a required parameter skipped by
    // named arguments is reported for `Closure::__invoke()` (user arginfo
    // is left to the closure itself).
    if let Some(last) = a.passed.iter().rposition(|&p| p) {
        if let Some(gap) = a.passed[..last].iter().position(|&p| !p) {
            if let Some(Func::Builtin(inner)) = vm.closure_data(&c).map(|d| d.func) {
                if gap < inner.required as usize {
                    let name = params
                        .get(gap)
                        .map_or_else(String::new, |p| p.1.to_string_lossy());
                    return Err(vm.make_throw(
                        "ArgumentCountError",
                        &format!(
                            "Closure::__invoke(): Argument #{} (${name}) not passed",
                            gap + 1
                        ),
                    ));
                }
            }
        }
    }
    let mut args = Vec::with_capacity(a.values.len());
    let mut named = std::mem::take(&mut a.named);
    for (i, v) in std::mem::take(&mut a.values)
        .into_vec()
        .into_iter()
        .enumerate()
    {
        if !a.passed.get(i).copied().unwrap_or(true) {
            continue;
        }
        let by_ref = params.get(i).is_some_and(|p| p.0);
        let v = if by_ref && !v.is_reference() {
            let name = params
                .get(i)
                .map_or_else(String::new, |p| p.1.to_string_lossy());
            vm.warning(&format!(
                "Closure::__invoke(): Argument #{} (${name}) must be passed by reference, value given",
                i + 1
            ))?;
            Value::Reference(PhpRef::new(v))
        } else {
            v
        };
        if i == args.len() {
            args.push(v);
        } else if let Some((_, name)) = params.get(i) {
            named.push((name.clone(), v));
        }
    }
    vm.call_value_named(&Value::Object(c), args, named)
}

/// Debug information of a closure (`zend_closure_get_debug_info`).
pub(crate) fn closure_debug_array(_vm: &mut Vm, o: &Obj) -> Option<ZArray> {
    object::internal::<ClosureData, _>(o, |d| closure_debug_table(d)).map(ZArray::from_table)
}

fn str_key(s: &str) -> ArrayKey {
    ArrayKey::Str(ZStr::from(s))
}

/// A static variable as shown by `var_dump` (references held only by the
/// closure are shown as plain values).
fn static_display(v: &Value) -> Value {
    match v.kind() {
        Kind::Reference(r) if r.refcount() == 1 => r.get(),
        _ => v.clone(),
    }
}

fn closure_debug_table(d: &ClosureData) -> HashTable {
    let mut t = HashTable::new();
    if d.fake {
        t.insert(
            str_key("function"),
            Value::Str(ZStr::from(closure_callable_name(d))),
        );
    } else {
        t.insert(str_key("name"), Value::Str(d.func.name().clone()));
        if let Func::User(u) = &d.func {
            t.insert(str_key("file"), Value::Str(u.code.filename.clone()));
            t.insert(str_key("line"), Value::Int(i64::from(u.line_start)));
        }
    }
    if let Func::User(u) = &d.func {
        let mut st = HashTable::new();
        if !d.fake {
            for (cv, v) in &d.vars {
                let n = u
                    .code
                    .cv_names
                    .get(*cv as usize)
                    .cloned()
                    .unwrap_or_default();
                st.insert(ArrayKey::Str(n), static_display(v));
            }
        }
        let names = static_var_names(u);
        if !names.is_empty() {
            let store = if d.fake {
                None
            } else {
                Some(d.statics.borrow())
            };
            let fstore = u.statics.borrow();
            let slots: &Vec<Option<PhpRef>> = store.as_deref().unwrap_or(&fstore);
            for (idx, name, init) in names {
                let v = match slots.get(idx as usize).and_then(Option::as_ref) {
                    Some(r) if r.refcount() == 1 => r.get(),
                    Some(r) => Value::Reference(r.clone()),
                    None => init,
                };
                st.insert(ArrayKey::Str(name), v);
            }
        }
        if !st.is_empty() {
            t.insert(str_key("static"), Value::Array(ZArray::from_table(st)));
        }
    }
    if let Some(this) = &d.this {
        t.insert(str_key("this"), Value::Object(this.clone()));
    }
    if d.magic_name.is_none() {
        let params = d.func.params();
        if !params.is_empty() {
            let required = d.func.required() as usize;
            let mut pt = HashTable::new();
            for (i, p) in params.iter().enumerate() {
                let key = format!("{}${}", if p.by_ref { "&" } else { "" }, p.name);
                let desc = if i >= required {
                    "<optional>"
                } else {
                    "<required>"
                };
                pt.insert(ArrayKey::Str(ZStr::from(key)), Value::Str(ZStr::from(desc)));
            }
            t.insert(str_key("parameter"), Value::Array(ZArray::from_table(pt)));
        }
    }
    t
}

/// `static $x` declarations of a function: (slot, name, value before the
/// declaration runs) in slot order, from the function's static variable
/// table (`op_array->static_variables`). Constant initializers are known at
/// compile time; others start as `null`.
fn static_var_names(u: &UserFunction) -> Vec<(u32, ZStr, Value)> {
    u.code
        .static_vars
        .iter()
        .zip(0u32..)
        .map(|(d, idx)| (idx, d.name.clone(), d.init.clone().unwrap_or_default()))
        .collect()
}

/// `Closure::__construct()`: private and empty (`private function
/// __construct() {}`, `Zend/zend_closures.stub.php`). `new Closure` never
/// reaches it: `zend_closure_get_constructor` throws first (the class's
/// `NO_NEW`). It is there for what reflection shows: a class with a
/// constructor that is not public is not instantiable
/// (`ReflectionClass::isInstantiable()`), and a tool that builds objects
/// from their constructors asks exactly that before it tries.
#[allow(clippy::unnecessary_wraps)] // native handler signature
fn closure_construct(_vm: &mut Vm, _a: &mut Args) -> VmResult<Value> {
    Ok(Value::Null)
}

/// Registers the `Closure` class.
pub(crate) fn register(vm: &mut Vm) {
    init_no_statics();
    ClassBuilder::new("Closure")
        .flags(cflags::FINAL | cflags::NO_NEW | cflags::NOT_SERIALIZABLE | cflags::NO_DYNAMIC_PROPERTIES)
        .internal(InternalKind::Closure)
        .method("__construct()", flags::PRIVATE, closure_construct)
        .method(
            "bind(Closure $closure, ?object $newThis, object|string|null $newScope = \"static\"): ?Closure",
            flags::PUBLIC | flags::STATIC,
            closure_bind,
        )
        .method(
            "bindTo(?object $newThis, object|string|null $newScope = \"static\"): ?Closure",
            flags::PUBLIC,
            closure_bind_to,
        )
        .method("call(object $newThis, mixed ...$args): mixed", flags::PUBLIC, closure_call_method)
        // Declared `callable`, but checked by the handler (zpp `Z_PARAM_ZVAL`)
        // to report "Failed to create closure from callable".
        .method(
            "fromCallable(@unchecked callable $callback): Closure",
            flags::PUBLIC | flags::STATIC,
            closure_from_callable,
        )
        .method("getCurrent(): Closure", flags::PUBLIC | flags::STATIC, closure_get_current)
        .register(vm);
}

#[cfg(test)]
mod tests;
