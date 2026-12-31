// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Generators (`Zend/zend_generators.c`).
//!
//! A generator owns its suspended frame; resuming pushes the frame and runs
//! a nested interpreter loop until the next `yield`, `yield from`, `return`
//! or uncaught exception.
//!
//! `yield from <generator>` follows php-src's delegation tree: the
//! delegating generator (a *child*) points at the generator it delegates to
//! (its *parent*). The innermost generator without a parent is the *root*;
//! it is the one actually executing, and its current key/value are the
//! current key/value of every leaf above it. Several generators may delegate
//! to the same generator, which is then shared. When a root finishes, the
//! child on the path to the generator being resumed receives the return
//! value and becomes the new root (`zend_generator_update_current`).
//! `yield from` over arrays and other `Traversable`s iterates them inside
//! the delegating generator ("delegated values").

use crate::builtins::classbuilder::ClassBuilder;
use crate::class::{cflags, InternalKind};
use crate::func::{flags, Args};
use crate::object;
use crate::vm::{Frame, FrameKind, Throw, Vm, VmResult};
use crate::vm_stack::{ExecuteData, Placeholder};
use php_runtime::Owned;
use php_runtime::{ArrayKey, HashTable, Obj, ObjWeak, Value, ZArray, ZStr};
use std::cell::Cell;

/// Generator state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GenState {
    /// Created, not yet started.
    Created,
    /// Suspended at a `yield` or `yield from`.
    Suspended,
    /// Suspended at a `yield`, with nothing to be done before its frame
    /// goes on: no exception to throw there and no frozen calls. (It
    /// delegates to nothing and has a current value.)
    Yielded,
    /// Currently running (`ZEND_GENERATOR_CURRENTLY_RUNNING`).
    Running,
    /// Finished (returned, threw or was destroyed): `execute_data == NULL`.
    Finished,
}

/// Values delegated to by `yield from` over a non-generator.
#[derive(Debug)]
pub enum Delegate {
    /// An array and the next position.
    Array(ZArray, u32),
    /// An `Iterator` and the number of elements fetched so far.
    Iter(Obj, u64),
}

/// A suspended `yield from`.
#[derive(Debug, Clone, Copy)]
pub struct YieldFrom {
    /// The temporary receiving the delegate's return value.
    pub dst: Option<u32>,
}

/// Internal state of a `Generator` object.
#[derive(Debug)]
#[allow(clippy::struct_excessive_bools)] // mirrors php-src's flag bits
pub struct GenData {
    /// State.
    pub state: GenState,
    /// Current key (`None` = UNDEF).
    pub key: Option<Value>,
    /// Current value (`None` = UNDEF: not yet primed).
    pub value: Option<Value>,
    /// `largest_used_integer_key`.
    pub largest_key: i64,
    /// Temporary receiving the sent value.
    pub send_target: Option<u32>,
    /// Return value (`None` = UNDEF).
    pub ret: Option<Value>,
    /// Delegated values of `yield from` over an array/`Traversable`.
    pub values: Option<Delegate>,
    /// Set while the frame is suspended at a `yield from`.
    pub yield_from: Option<YieldFrom>,
    /// The generator delegated to (`node.parent`).
    pub parent: Option<Obj>,
    /// Generators delegating to this one (`node.children`).
    children: Children,
    /// The root [`current_root`] found last (`node.ptr.root`) and the
    /// [`EPOCH`] it was found in.
    root: Option<(ObjWeak, u64)>,
    /// The address of the generator that found this one as its root last
    /// (`node.ptr.leaf`), to be compared only.
    leaf: usize,
    /// `ZEND_GENERATOR_DO_INIT`.
    do_init: bool,
    /// `ZEND_GENERATOR_AT_FIRST_YIELD`.
    at_first_yield: bool,
    /// `ZEND_GENERATOR_FORCED_CLOSE`.
    forced_close: bool,
    /// Exception to throw at the suspension point on the next resume.
    pending_exc: Option<Obj>,
    /// Delegated generators currently being resumed on behalf of this one
    /// ([`Vm::gen_enter`]).
    resuming: Vec<ObjWeak>,
    /// The function it runs (`generator->func`): the request's, or the copy
    /// of [`Self::closure`].
    func: *const crate::zend_execute::OpArray,
    /// The closure a closure's generator runs (`generator->func`): kept
    /// until the generator object is freed, not just while its frame
    /// lives (`zend_generator_free_storage`).
    pub(crate) closure: Option<Obj>,
    /// The generator's frame (`generator->execute_data`), `None` once
    /// finished.
    pub(crate) zf: Option<crate::zend_execute::ZendGenFrame>,
}

/// `node.child`: the generators delegating to one (each holds it).
#[derive(Debug, Default)]
enum Children {
    #[default]
    None,
    One(ObjWeak),
    Many(Vec<ObjWeak>),
}

impl Children {
    fn add(&mut self, child: ObjWeak) {
        *self = match std::mem::take(self) {
            Children::None => Children::One(child),
            Children::One(first) => Children::Many(vec![first, child]),
            Children::Many(mut all) => {
                all.push(child);
                Children::Many(all)
            }
        };
    }

    fn remove(&mut self, child: &ObjWeak) {
        match self {
            Children::One(c) if ObjWeak::ptr_eq(c, child) => *self = Children::None,
            Children::Many(all) => {
                all.retain(|c| !ObjWeak::ptr_eq(c, child) && c.strong_count() > 0);
                if all.len() < 2 {
                    *self = all.pop().map_or(Children::None, Children::One);
                }
            }
            _ => {}
        }
    }

    fn is_empty(&self) -> bool {
        matches!(self, Children::None)
    }

    /// The child when it is the only one.
    fn only(&self) -> Option<Obj> {
        match self {
            Children::One(c) => c.upgrade(),
            _ => None,
        }
    }

    fn all(&self) -> Vec<Obj> {
        match self {
            Children::None => Vec::new(),
            Children::One(c) => c.upgrade().into_iter().collect(),
            Children::Many(all) => all.iter().filter_map(ObjWeak::upgrade).collect(),
        }
    }
}

thread_local! {
    /// Bumped when a generator stops delegating to one that goes on, for
    /// the generators that delegate to it: the root each of them found
    /// ([`GenData::root`]) may no longer be its own.
    static EPOCH: Cell<u64> = const { Cell::new(0) };
    /// Frames on C's ops of generators [`close`] closed, which the VM
    /// releases next ([`Vm::free_closed_gen_frames`]).
    static ZF_CLOSED: std::cell::RefCell<Vec<crate::zend_execute::ZendGenFrame>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

impl GenData {
    /// `ZEND_GENERATOR_CURRENTLY_RUNNING` as the collector sees it.
    pub(crate) fn gc_running(&self) -> bool {
        self.state == GenState::Running
    }
}

fn epoch() -> u64 {
    EPOCH.with(Cell::get)
}

fn bump_epoch() {
    EPOCH.with(|e| e.set(e.get() + 1));
}

/// Runs `f` on the state of generator `g`; `None` when it is gone.
#[inline]
fn with<R>(g: &Obj, f: impl FnOnce(&mut GenData) -> R) -> Option<R> {
    // SAFETY: `g` is a generator, made with its state inline: the class is
    // final and has one maker ([`Vm::zend_generator_object`]), and any
    // other object is asked with [`object::has_internal`] first.
    unsafe { object::native_cell::<GenData>(g) }
        .borrow_mut()
        .as_mut()
        .map(f)
}

/// The closure a closure's generator on C's ops runs: held by the
/// generator object.
pub(crate) fn set_closure(g: &Obj, c: Obj) {
    let _ = with(g, |d| d.closure = Some(c));
}

/// Whether the generator's function yields by reference (declared
/// `function &`).
pub(crate) fn yields_by_ref(d: &GenData) -> bool {
    d.zf.as_ref()
        .is_some_and(crate::zend_execute::ZendGenFrame::returns_ref)
}

/// The state of generator `g`, for the steps taken once per element, where
/// [`with`] asks each time what is known: null when it is gone.
///
/// # Safety
/// `g` is a generator. The state is not used once `g` may be freed, and no
/// reference to it is held across code that uses [`with`].
#[inline]
unsafe fn state_ptr(g: &Obj) -> *mut GenData {
    // SAFETY: a generator is made with its state inline
    // ([`Vm::zend_generator_object`]).
    unsafe {
        (*object::native_state::<GenData>(g))
            .as_mut()
            .map_or(std::ptr::null_mut(), std::ptr::from_mut)
    }
}

/// Has `e` thrown at the suspension point when the generator goes on.
fn throw_in(d: &mut GenData, e: Obj) {
    d.pending_exc = Some(e);
    if d.state == GenState::Yielded {
        d.state = GenState::Suspended;
    }
}

fn state(g: &Obj) -> GenState {
    with(g, |d| d.state).unwrap_or(GenState::Finished)
}

fn finished(g: &Obj) -> bool {
    state(g) == GenState::Finished
}

fn parent_of(g: &Obj) -> Option<Obj> {
    with(g, |d| d.parent.clone()).flatten()
}

fn children_of(g: &Obj) -> Vec<Obj> {
    with(g, |d| d.children.all()).unwrap_or_default()
}

fn remove_child(parent: &Obj, child: &Obj) {
    let child = child.downgrade();
    with(parent, |d| d.children.remove(&child));
}

/// Removes `g` from its parent's children and clears its parent link.
fn detach(g: &Obj) {
    let Some((parent, leaf)) = with(g, |d| {
        d.root = None;
        d.parent.take().map(|p| (p, d.children.is_empty()))
    })
    .flatten() else {
        return;
    };
    remove_child(&parent, g);
    // (A finished root is nobody's any more: [`current_root`] asks.)
    if !leaf && !finished(&parent) {
        bump_epoch();
    }
}

/// The root of the delegation tree of `g` as it was left
/// (`zend_generator_update_root`; it may have finished meanwhile), or
/// `None` when `g` delegates to nothing.
#[inline]
fn current_root(g: &Obj) -> Option<Obj> {
    // The one found last, going on: the usual answer.
    // SAFETY: `g` and what it delegates to are generators, both held; no
    // other code runs.
    unsafe {
        let d = state_ptr(g).as_ref()?;
        d.parent.as_ref()?;
        if let Some((w, e)) = &d.root {
            if *e == epoch() {
                if let Some(root) = w.upgrade() {
                    if state_ptr(&root)
                        .as_ref()
                        .is_some_and(|r| r.parent.is_none() && r.state != GenState::Finished)
                    {
                        return Some(root);
                    }
                }
            }
        }
    }
    find_root(g)
}

/// [`current_root`] looked for: from the one found last, which delegates
/// itself by now, or from the generator `g` delegates to.
fn find_root(g: &Obj) -> Option<Obj> {
    let now = epoch();
    let last = with(g, |d| match &d.root {
        Some((w, e)) if *e == now => w.upgrade(),
        _ => None,
    })
    .flatten();
    let mut root = match last {
        Some(last) => {
            let (done, mine) = with(&last, |d| {
                (d.state == GenState::Finished, d.leaf == g.addr())
            })
            .unwrap_or((true, false));
            if done && mine {
                return Some(last);
            }
            // (Another leaf may have gone on past one that finished.)
            if done {
                parent_of(g)?
            } else {
                last
            }
        }
        None => parent_of(g)?,
    };
    while let Some(p) = parent_of(&root) {
        root = p;
    }
    keep_root(g, &root);
    Some(root)
}

/// Notes `root` as the one `g` exposes (`node.ptr.root`), and in it that `g`
/// was the last to ask (`node.ptr.leaf`).
fn keep_root(g: &Obj, root: &Obj) {
    let w = root.downgrade();
    let now = epoch();
    with(g, |d| d.root = Some((w, now)));
    with(root, |d| d.leaf = g.addr());
}

/// `check_node_running_in_fiber`: whether `g` runs, or a generator that
/// delegates to it, directly or not, waits for the one running for it. (One
/// that delegates no longer has gone on elsewhere, while a destructor of what
/// the other held has suspended a fiber.)
fn on_running_path(g: &Obj) -> bool {
    let mut todo = vec![g.clone()];
    while let Some(cur) = todo.pop() {
        let (is_running, has_resuming) = with(&cur, |d| {
            (
                d.state == GenState::Running,
                !d.resuming.is_empty() && d.parent.is_some(),
            )
        })
        .unwrap_or((false, false));
        if is_running {
            return true;
        }
        if has_resuming {
            let targets: Vec<Obj> = with(&cur, |d| {
                d.resuming.iter().filter_map(ObjWeak::upgrade).collect()
            })
            .unwrap_or_default();
            if !targets.is_empty() {
                let mut p = parent_of(&cur);
                while let Some(anc) = p {
                    if targets.iter().any(|t| Obj::ptr_eq(t, &anc)) {
                        return true;
                    }
                    p = parent_of(&anc);
                }
            }
        }
        todo.extend(children_of(&cur));
    }
    false
}

/// `zend_generator_check_placeholder_frame`: the frames of the generators
/// from `leaf` to the last one that delegates linked, the first called from
/// `caller`; the last of them, `caller` itself when `leaf` no longer
/// delegates. ([`Vm::gen_enter`]; linked when a walk over the frames comes
/// by.)
///
/// # Safety
/// `caller` is a live frame, or null.
pub(crate) unsafe fn delegating_frames(leaf: &Obj, caller: *mut ExecuteData) -> *mut ExecuteData {
    let mut g = leaf.clone();
    let mut link = caller;
    while let Some(p) = parent_of(&g) {
        if let Some(f) = with(&g, |d| d.zf.as_ref().map(|zf| zf.ex)).flatten() {
            // SAFETY: a generator that delegates is suspended, its frame its
            // own.
            unsafe { (*f).prev_execute_data = link };
            link = f;
        }
        g = p;
    }
    link
}

/// Closes a generator whose frame is gone (`zend_generator_close`).
fn close(g: &Obj) {
    with(g, |d| {
        d.state = GenState::Finished;
        if let Some(zf) = d.zf.take() {
            ZF_CLOSED.with(|z| z.borrow_mut().push(zf));
        }
        d.values = None;
        d.yield_from = None;
        d.send_target = None;
    });
    detach(g);
    // Nothing is left for `zend_generator_dtor_storage` to do (no frame,
    // no `finally` to run, detached from its delegation tree): the object
    // is freed with its last handle instead of being queued for the
    // destructor call (`ObjectData::release_last`), which a `foreach` over
    // a generator that ran to its end paid every time (a frame for the
    // `dtor_obj` handler, the queue, the safe point).
    if let Some(d) = g.downcast_ref::<object::ObjectData>() {
        d.flags.set(d.flags.get() | object::oflags::DESTRUCTED);
    }
}

/// `zend_generator_dtor_storage` of a generator whose last handle is
/// being released, when it needs neither the VM nor a call: the generator
/// is not running or lent, is outside any delegation tree, has no call in
/// preparation and is not suspended inside a `try` with a `finally`. Its
/// frame is closed in place ([`close`]) and `true` returned: the object
/// is then freed at once instead of being queued for the destructor call.
/// `false`, nothing changed, for anything else (`Vm::gen_destroy`'s).
pub(crate) fn close_on_release(g: &Obj) -> bool {
    let Some(d) = g.downcast_ref::<object::ObjectData>() else {
        return false;
    };
    // The state is being worked on (a release from inside the generator).
    if object::inline_state_busy::<GenData>(d) {
        return false;
    }
    let simple = with(g, |d| {
        d.state != GenState::Running
            && d.zf.is_none()
            && d.resuming.is_empty()
            && d.parent.is_none()
            && d.children.is_empty()
    })
    .unwrap_or(false);
    if simple {
        close(g);
    }
    simple
}

/// Takes `gen`, which has run, out of the list of those being resumed.
#[inline]
fn done_resuming(resuming: &mut Vec<ObjWeak>, gen: &Obj) {
    // The one that was added last, unless a fiber came between.
    if resuming.last().is_some_and(|w| w.addr() == gen.addr()) {
        resuming.pop();
    } else if let Some(pos) = resuming.iter().rposition(|w| w.addr() == gen.addr()) {
        resuming.swap_remove(pos);
    } else {
        resuming.retain(|w| w.strong_count() > 0);
    }
}

/// What [`Vm::gen_step`] did.
pub(crate) enum Stepped {
    /// Nothing: the step is not a plain one ([`Vm::gen_next`] takes it).
    No,
    /// The step, which ended at a `yield`: the generator whose key and
    /// value are the current ones.
    Item(*const GenData),
    /// The step; what the generator exposes is to be asked.
    Other,
}

impl GenData {
    /// The key and value at a `yield` ([`Stepped::Item`]).
    #[inline]
    pub(crate) fn item(&self, want_key: bool) -> (Value, Value) {
        let key = match &self.key {
            Some(k) if want_key => k.deref(),
            _ => Value::Null,
        };
        (key, self.value.clone().unwrap_or_default())
    }

    /// The value at a `yield`, a reference followed, written to `to`.
    ///
    /// # Safety
    /// `to` is a slot whose value has been let go of.
    #[inline]
    pub(crate) unsafe fn copy_value_to(&self, to: *mut Value) {
        let value = self.value.as_ref().map_or(Value::Null, Value::deref);
        // SAFETY: the caller's.
        unsafe { std::ptr::write(to, value) };
    }
}

/// Whether resuming the generator is one run of its own frame
/// ([`Vm::gen_resume_plain`]): it delegates to nothing and is suspended
/// at a plain `yield` or not started yet, with nothing to initialise, no
/// delegated values and no exception to throw in. Answering yes, it is no
/// longer at its first `yield` (as `zend_generator_resume` clears
/// `ZEND_GENERATOR_AT_FIRST_YIELD` before the run).
fn resumes_plainly(d: &mut GenData) -> bool {
    let plain = match d.state {
        GenState::Yielded => true,
        GenState::Suspended | GenState::Created => {
            d.parent.is_none()
                && !d.do_init
                && d.values.is_none()
                && d.pending_exc.is_none()
                && d.zf.is_some()
        }
        GenState::Running | GenState::Finished => false,
    };
    if plain {
        d.at_first_yield = false;
    }
    plain
}

/// `zend_generator_freeze_call_stack` after a run of a frame that suspended
/// with calls in preparation.
fn freeze_calls(d: &mut GenData, stack: *mut crate::vm_stack::VmStack) {
    if let Some(zf) = d.zf.as_mut() {
        // SAFETY: the generator's own frame, suspended; the current stack.
        unsafe {
            if zf.has_calls() {
                zf.freeze_calls(stack);
                if d.state == GenState::Yielded {
                    d.state = GenState::Suspended;
                }
            }
        }
    }
}

/// `ZEND_GENERATOR_FORCED_CLOSE`.
pub(crate) fn is_forced_close(g: &Obj) -> bool {
    with(g, |d| d.forced_close).unwrap_or(false)
}

/// `ZEND_YIELD` on C's ops: the value and key (or the next integer key)
/// and the send target (a variable of the frame) stored; suspended.
/// `false`, with nothing stored, in a force-closed generator
/// (`ZEND_GENERATOR_FORCED_CLOSE`: the yield throws).
///
/// # Safety
/// `g` is the generator running.
#[must_use]
#[inline]
pub(crate) unsafe fn zend_yielded(
    g: &Obj,
    value: Value,
    key: Option<Value>,
    send_target: Option<u32>,
) -> bool {
    // SAFETY: the caller's: `g` has its state while it runs; the reference
    // ends before anything is released.
    let (old_key, old_value) = unsafe {
        let d = &mut *state_ptr(g);
        if d.forced_close {
            std::hint::cold_path();
            drop(value);
            drop(key);
            return false;
        }
        let key = match key {
            None => {
                d.largest_key += 1;
                Value::Int(d.largest_key)
            }
            Some(k) => {
                if let Some(i) = k.as_int() {
                    d.largest_key = d.largest_key.max(i);
                }
                k
            }
        };
        d.send_target = send_target;
        d.state = GenState::Yielded;
        (d.key.replace(key), d.value.replace(value))
    };
    drop(old_key);
    drop(old_value);
    true
}

/// The internal "graceful exit" object used to unwind a force-closed
/// generator through its `finally` blocks.
fn is_graceful(e: &Obj) -> bool {
    crate::fiber::is_graceful_exit(e)
}

/// Removes graceful-exit objects linked as `previous` of `e` (an exception
/// thrown by a `finally` block while force-closing).
pub(crate) fn strip_graceful_previous(e: &Obj) {
    let mut cur = e.clone();
    for _ in 0..10_000 {
        match crate::exceptions::get_base_prop(&cur, "previous").map(Value::into_owned) {
            Some(Owned::Object(p)) if is_graceful(&p) => {
                crate::exceptions::set_base_prop(&cur, "previous", Value::Null);
                return;
            }
            Some(Owned::Object(p)) => cur = p,
            _ => return,
        }
    }
}

impl Vm {
    /// The `Generator` of `ZEND_GENERATOR_CREATE` on C's ops, its frame
    /// `zf`.
    pub(crate) fn zend_generator_object(
        &mut self,
        oa: &crate::zend_execute::OpArray,
        zf: crate::zend_execute::ZendGenFrame,
    ) -> Obj {
        if self.generator_cls.is_none() {
            self.generator_cls = self.classes.get(&b"generator"[..]).cloned();
        }
        let cls = self.generator_cls.clone().expect("Generator class");
        // In the object's own block, as `zend_generator` is.
        object::new_native_object_from(cls, true, || GenData {
            state: GenState::Created,
            key: None,
            value: None,
            largest_key: -1,
            send_target: None,
            ret: None,
            values: None,
            yield_from: None,
            parent: None,
            children: Children::None,
            root: None,
            leaf: 0,
            do_init: false,
            at_first_yield: false,
            forced_close: false,
            pending_exc: None,
            resuming: Vec::new(),
            func: std::ptr::from_ref(oa),
            closure: None,
            zf: Some(zf),
        })
    }

    /// `ZEND_GENERATOR_RETURN` on C's ops: the return value stored, the
    /// frame closed (`zend_generator_close(generator, 1)`).
    pub(crate) fn zend_generator_finish(&mut self, g: &Obj, v: Value) {
        let zf = with(g, |d| {
            d.ret = Some(v);
            d.zf.take()
        })
        .flatten();
        close(g);
        if let Some(zf) = zf {
            zf.close(self, true);
        }
    }

    /// An exception left a generator's frame on C's ops: closed.
    pub(crate) fn zend_generator_abort(&mut self, g: &Obj) {
        let zf = with(g, |d| d.zf.take()).flatten();
        close(g);
        if let Some(zf) = zf {
            zf.close(self, true);
        }
    }

    /// Releases the frames on C's ops of the generators [`close`] closed
    /// before they finished.
    pub(crate) fn free_closed_gen_frames(&mut self) {
        loop {
            let Some(zf) = ZF_CLOSED.with(|z| z.borrow_mut().pop()) else {
                break;
            };
            zf.close(self, false);
        }
    }

    /// `ZEND_YIELD_FROM` on C's ops of `src` by the running generator `g`
    /// (`dst`: the result's variable): `Some` of the result when it goes on
    /// at once (a generator that already returned), `None` once the
    /// delegation is set up and `g` suspends.
    pub(crate) fn zend_yield_from(
        &mut self,
        g: &Obj,
        src: Value,
        dst: Option<u32>,
    ) -> VmResult<Option<Value>> {
        if with(g, |d| d.forced_close).unwrap_or(false) {
            return Err(self.make_throw(
                "Error",
                "Cannot use \"yield from\" in a force-closed generator",
            ));
        }
        match src.deref().into_owned() {
            Owned::Array(a) => {
                with(g, |d| d.values = Some(Delegate::Array(a, 0)));
            }
            Owned::Object(o) if object::has_internal::<GenData>(&o) => {
                // `new_gen->execute_data == NULL` first: a finished generator
                // cannot be delegated to, whatever it returned.
                if finished(&o) {
                    return Err(self.make_throw(
                        "Error",
                        "Generator passed to yield from was aborted without proper return and is unable to continue",
                    ));
                }
                if let Some(r) = with(&o, |d| d.ret.clone()).flatten() {
                    return Ok(Some(r));
                }
                let cur = self.gen_get_current(&o)?;
                if Obj::ptr_eq(&cur, g) {
                    return Err(self.make_throw(
                        "Error",
                        "Impossible to yield from the Generator being currently run",
                    ));
                }
                // `zend_generator_yield_from`.
                let weak = g.downgrade();
                with(&o, |d| d.children.add(weak));
                with(g, |d| {
                    d.parent = Some(o.clone());
                    d.do_init = true;
                });
            }
            Owned::Object(o) if object::class_of(&o).is_traversable() => {
                let it = self.get_iterator(&o)?;
                if object::has_internal::<GenData>(&it) {
                    // (Its iterator function: no frame of `rewind()`.)
                    self.holding(&[&it], |vm| vm.gen_rewind(&it))?;
                } else {
                    self.call_method_name(&it, "rewind", Vec::new())?;
                }
                with(g, |d| d.values = Some(Delegate::Iter(it, 0)));
            }
            _ => {
                return Err(self.make_throw(
                    "Error",
                    "Can use \"yield from\" only with arrays and Traversables",
                ));
            }
        }
        with(g, |d| {
            d.send_target = None;
            d.yield_from = Some(YieldFrom { dst });
            d.state = GenState::Suspended;
        });
        Ok(None)
    }

    /// `zend_generator_get_current`: the generator whose key/value `g`
    /// currently exposes (the root of its delegation tree).
    pub(crate) fn gen_get_current(&mut self, g: &Obj) -> VmResult<Obj> {
        match current_root(g) {
            None => Ok(g.clone()),
            Some(root) if finished(&root) => self.gen_update_current(g, &root, false),
            Some(root) => Ok(root),
        }
    }

    /// `zend_generator_update_current`: the root finished; its child on
    /// the path to `g` takes over and receives the return value.
    fn gen_update_current(
        &mut self,
        g: &Obj,
        old_root: &Obj,
        exception_pending: bool,
    ) -> VmResult<Obj> {
        // Walk down single-child chains from the old root, else up from g.
        let mut cur = old_root.clone();
        let mut found = None;
        loop {
            if !finished(&cur) {
                found = Some(cur);
                break;
            }
            let Some(child) = with(&cur, |d| d.children.only()).flatten() else {
                break;
            };
            cur = child;
        }
        let new_root = found.unwrap_or_else(|| {
            let mut n = g.clone();
            while let Some(p) = parent_of(&n) {
                if finished(&p) {
                    break;
                }
                n = p;
            }
            n
        });
        let Some(new_parent) = parent_of(&new_root) else {
            return Ok(new_root);
        };
        // `zend_generator_remove_child`.
        detach(&new_root);
        if !Obj::ptr_eq(&new_root, g) {
            keep_root(g, &new_root);
        }
        let at_yield_from = with(&new_root, |d| d.yield_from).flatten();
        if !exception_pending {
            if let Some(YieldFrom { dst }) = at_yield_from {
                let ret = with(&new_parent, |d| d.ret.clone()).flatten();
                if let Some(r) = ret {
                    let pv = with(&new_parent, |d| d.value.clone()).flatten();
                    with(&new_root, |d| {
                        if pv.is_some() {
                            d.value = pv;
                        }
                        if let (Some(t), Some(zf)) = (dst, d.zf.as_ref()) {
                            // The `yield from`'s result variable on C's ops.
                            // SAFETY: the suspended frame's variable.
                            unsafe {
                                drop(std::ptr::replace(
                                    crate::zend_execute::frame_var(zf.ex, t),
                                    r,
                                ))
                            };
                        }
                    });
                } else {
                    let e = self.gen_closed_exception(g, &new_root)?;
                    with(&new_root, |d| throw_in(d, e));
                    if state(old_root) != GenState::Running {
                        self.gen_resume(g)?;
                        return self.gen_get_current(g);
                    }
                }
            }
        }
        Ok(new_root)
    }

    /// Runs `f` with `objs` registered as handles native code holds
    /// ([`Vm::gc_aliases`]): each must stay alive meanwhile.
    fn holding<R>(&mut self, objs: &[&Obj], f: impl FnOnce(&mut Vm) -> R) -> R {
        let mark = self.gc_aliases.len();
        for o in objs {
            // SAFETY: an `Obj` is one word; the alias is never dropped.
            self.gc_aliases
                .push(unsafe { std::mem::transmute_copy::<Obj, usize>(o) });
        }
        let r = f(self);
        self.gc_aliases.truncate(mark);
        r
    }

    /// Runs `f` with `g`'s frame on C's ops current (called from `caller`),
    /// as `zend_generator_resume` has it while a delegated
    /// iterator runs; without one, just `f`.
    fn with_zend_gen_current<R>(
        &mut self,
        g: &Obj,
        caller: *mut ExecuteData,
        f: impl FnOnce(&mut Vm) -> R,
    ) -> R {
        let Some(ex) = with(g, |d| d.zf.as_ref().map(|zf| zf.ex)).flatten() else {
            return f(self);
        };
        let orig = self.current_execute_data;
        // SAFETY: the generator's suspended frame.
        unsafe { (*ex).prev_execute_data = caller };
        self.current_execute_data = ex;
        let saved_base = std::mem::replace(&mut self.zend_old_base, self.frames.len());
        let r = f(self);
        self.zend_old_base = saved_base;
        self.current_execute_data = orig;
        // SAFETY: as above.
        unsafe { (*ex).prev_execute_data = std::ptr::null_mut() };
        r
    }

    /// `zend_generator_update_current`'s exception, thrown in the frame of
    /// `new_root`, which goes on for `g`.
    fn gen_closed_exception(&mut self, g: &Obj, new_root: &Obj) -> VmResult<Obj> {
        let mut fake = Placeholder::new();
        let caller = self.gen_enter(g, new_root, &mut fake);
        let resumer = self.current_execute_data;
        // C's trace shows the generator twice here: it still delegates for
        // `zend_generator_check_placeholder_frame`, which puts its frame
        // among the delegating ones.
        let again = with(new_root, |d| {
            d.zf.as_ref()
                .filter(|_| caller != resumer)
                .map(|zf| zf.shown_again(caller))
        })
        .flatten();
        let from = again
            .as_ref()
            .map_or(caller, |b| b.as_ptr().cast_mut().cast());
        let r = self.with_zend_gen_current(new_root, from, |vm| {
            vm.create_exception(
                "ClosedGeneratorException",
                "Generator yielded from aborted, no return value available",
                0,
            )
        });
        self.gen_leave(g, new_root, caller);
        r
    }

    /// `zend_generator_get_next_delegated_value`. Returns `true` when a
    /// value was produced.
    fn gen_next_delegated(&mut self, g: &Obj) -> VmResult<bool> {
        let Some(del) = with(g, |d| d.values.take()).flatten() else {
            return Ok(false);
        };
        match del {
            Delegate::Array(arr, pos) => {
                let at = arr.valid_pos(pos);
                if let Some((key, val)) = arr.at(at) {
                    // (`ZVAL_COPY`: a reference in the array is handed on.)
                    let (key, val) = (key.to_value(), val.clone());
                    with(g, |d| {
                        d.value = Some(val);
                        d.key = Some(key);
                        d.values = Some(Delegate::Array(arr.clone(), at + 1));
                    });
                    return Ok(true);
                }
                Ok(false)
            }
            Delegate::Iter(it, index) if object::has_internal::<GenData>(&it) => {
                // A generator behind an `IteratorAggregate`: its iterator
                // functions, without `Generator->next()` call frames. (Taken
                // out of `g` meanwhile: held here.)
                let r = self.holding(&[&it], |vm| -> VmResult<Option<(Value, Value)>> {
                    if index > 0 {
                        vm.gen_next(&it)?;
                    }
                    if !vm.gen_valid(&it)? {
                        return Ok(None);
                    }
                    vm.gen_current(&it).map(Some)
                })?;
                let Some((key, val)) = r else {
                    return Ok(false);
                };
                with(g, |d| {
                    d.value = Some(val);
                    d.key = Some(key);
                    d.values = Some(Delegate::Iter(it, index + 1));
                });
                Ok(true)
            }
            Delegate::Iter(it, index) => {
                let r = self.holding(&[&it], |vm| -> VmResult<Option<(Value, Value)>> {
                    if index > 0 {
                        vm.call_method_name(&it, "next", Vec::new())?;
                    }
                    let valid = vm.call_method_name(&it, "valid", Vec::new())?;
                    if !vm.to_bool(&valid)? {
                        return Ok(None);
                    }
                    let v = vm.call_method_name(&it, "current", Vec::new())?;
                    let k = vm.call_method_name(&it, "key", Vec::new())?;
                    Ok(Some((v, k)))
                })?;
                let Some((v, k)) = r else {
                    return Ok(false);
                };
                with(g, |d| {
                    d.value = Some(v);
                    d.key = Some(k);
                    d.values = Some(Delegate::Iter(it, index + 1));
                });
                Ok(true)
            }
        }
    }

    /// Runs `g`'s frame until it suspends or finishes, throwing its
    /// pending exception (if any) at the suspension point first. `caller`
    /// is the frame it is called from ([`Vm::gen_enter`]).
    fn gen_run(&mut self, g: &Obj, caller: *mut ExecuteData) -> VmResult<()> {
        // A frame on C's ops: `zend_generator_resume`'s `zend_execute_ex`.
        let stack = self.vm_stack;
        if let Some((gex, exc, values)) = with(g, |d| {
            let zf = d.zf.as_mut()?;
            // `zend_generator_restore_call_stack`.
            // SAFETY: the suspended frame; the current VM stack.
            unsafe { zf.restore_calls(stack) };
            let gex = zf.ex;
            d.state = GenState::Running;
            d.yield_from = None;
            let exc = d.pending_exc.take();
            // `zend_generator_throw_exception`: an array or iterator
            // delegated to is released with the exception thrown in.
            let values = if exc.is_some() { d.values.take() } else { None };
            Some((gex, exc, values))
        })
        .flatten()
        {
            // SAFETY: the suspended frame the generator owns; it stays
            // while it runs (only its return or unwinding frees it).
            let r = unsafe {
                crate::zend_execute::zend_generator_execute(self, gex, caller, exc, values)
            };
            // `zend_observer_fcall_end(generator->execute_data,
            // &generator->value)` of a generator that still has its frame
            // (it yielded; its return's is `ZEND_GENERATOR_RETURN`'s).
            if self.observer.enabled {
                if let Some(v) = with(g, |d| d.zf.as_ref().map(|_| d.value.clone())).flatten() {
                    let v = v.unwrap_or_default();
                    // SAFETY: the generator's frame, live while it has one.
                    unsafe { self.zend_observer_fcall_end(gex, &raw const v) };
                }
            }
            with(g, |d| freeze_calls(d, self.vm_stack));
            if r.is_err() && state(g) != GenState::Finished {
                // (Exit or a fatal error: the frame unwound.)
                close(g);
                self.free_closed_gen_frames();
            }
            return r;
        }
        close(g);
        Ok(())
    }

    /// Whether a generator resumed now is so by an internal function whose
    /// frame is not in the chain of `EG(current_execute_data)`, the
    /// generator's `prev_execute_data` (`LimitIterator::next()` called by
    /// a `foreach`).
    #[inline]
    fn resumed_by_builtin(&self) -> bool {
        php_runtime::hint::unexpected(self.frames.len() > self.zend_old_base)
            && crate::zend_execute::hides_builtins(self)
    }

    /// Runs `run` with those frames in the chain.
    #[cold]
    fn in_builtins_frames(&mut self, run: impl FnOnce(&mut Vm) -> VmResult<()>) -> VmResult<()> {
        crate::zend_execute::in_builtin_frames(self, |vm| run(vm).map(|()| Value::Null)).map(drop)
    }

    /// `zend_generator_resume`.
    fn gen_resume(&mut self, orig: &Obj) -> VmResult<()> {
        if self.resumed_by_builtin() {
            return self.in_builtins_frames(|vm| vm.gen_resume(orig));
        }
        if with(orig, resumes_plainly).unwrap_or(false) {
            self.gen_resume_plain(orig)
        } else {
            self.gen_resume_chain(orig)
        }
    }

    /// [`Vm::gen_resume`] of a generator [`resumes_plainly`] answered for:
    /// the steps the general loop would take (its current generator is
    /// `orig` itself).
    fn gen_resume_plain(&mut self, orig: &Obj) -> VmResult<()> {
        self.gen_run(orig, self.current_execute_data)?;
        if with(orig, |d| {
            d.state == GenState::Finished || d.yield_from.is_none()
        })
        .unwrap_or(true)
        {
            return Ok(());
        }
        // Suspended at a `yield from`: carry on as the general loop does
        // after its first run.
        self.gen_resume_chain(orig)
    }

    /// `zend_generator_resume`'s loop: the generator `orig` exposes found
    /// and run, again while a `yield from` begins or ends.
    fn gen_resume_chain(&mut self, orig: &Obj) -> VmResult<()> {
        let gen = self.gen_get_current(orig)?;
        if finished(&gen) {
            return Ok(());
        }
        self.gen_resume_loop(orig, gen, None)
    }

    /// [`Vm::gen_resume_chain`] from the generator `gen` on, which `orig`
    /// exposes: `ran` is how its run ended when the caller ran it already
    /// ([`Vm::gen_step_delegated`]), and the loop goes on after that run.
    #[inline(never)]
    fn gen_resume_loop(
        &mut self,
        orig: &Obj,
        mut gen: Obj,
        mut ran: Option<VmResult<()>>,
    ) -> VmResult<()> {
        let mut delegator = orig.clone();
        loop {
            let r = match ran.take() {
                Some(r) => r,
                None => match self.gen_resume_one(orig, &gen, &delegator)? {
                    Some(r) => r,
                    None => return Ok(()),
                },
            };
            match r {
                Ok(()) => {}
                Err(Throw::Exception(e)) => {
                    if Obj::ptr_eq(&gen, orig) {
                        return Err(Throw::Exception(e));
                    }
                    // Rethrow into the generator that delegated to it.
                    let next = match current_root(orig) {
                        Some(root) if finished(&root) => {
                            self.gen_update_current(orig, &root, true)?
                        }
                        Some(root) => root,
                        None => orig.clone(),
                    };
                    if finished(&next) {
                        return Err(Throw::Exception(e));
                    }
                    with(&next, |d| {
                        d.values = None;
                        throw_in(d, e);
                    });
                    gen = next;
                    delegator = orig.clone();
                    continue;
                }
                Err(t) => return Err(t),
            }
            // Where the run left it, in one state access.
            let (done, delegates, returned) = with(&gen, |d| {
                (
                    d.state == GenState::Finished,
                    d.yield_from.is_some(),
                    d.ret.is_some(),
                )
            })
            .unwrap_or((true, false, false));
            if !done && delegates {
                delegator = gen.clone();
                gen = self.gen_get_current(orig)?;
                continue;
            }
            if !Obj::ptr_eq(&gen, orig) && done && returned {
                delegator = orig.clone();
                gen = self.gen_get_current(orig)?;
                if finished(&gen) {
                    return Ok(());
                }
                continue;
            }
            return Ok(());
        }
    }

    /// One round of [`Vm::gen_resume_loop`]: `gen`, which `orig` exposes,
    /// run (its delegated iterator stepped first), and how the run ended;
    /// `None` when nothing is left to do (a primed generator is not run
    /// for `ZEND_GENERATOR_DO_INIT`, or the iterator had another element).
    fn gen_resume_one(
        &mut self,
        orig: &Obj,
        gen: &Obj,
        delegator: &Obj,
    ) -> VmResult<Option<VmResult<()>>> {
        // What the generator to run holds, in one state access.
        let (running, primed, has_values) = with(gen, |d| {
            let quiet = d.pending_exc.is_none();
            (
                d.state == GenState::Running,
                d.value.is_some() && quiet,
                d.values.is_some() && quiet,
            )
        })
        .unwrap_or_default();
        if running {
            return Err(self.make_throw("Error", "Cannot resume an already running generator"));
        }
        // `ZEND_GENERATOR_DO_INIT` of the delegating generator taken
        // (a primed generator is not run for it), and `orig` no longer
        // at its first `yield`.
        let do_init = if Obj::ptr_eq(delegator, orig) {
            with(orig, |d| {
                let init = std::mem::take(&mut d.do_init);
                if !(init && primed) {
                    d.at_first_yield = false;
                }
                init
            })
            .unwrap_or(false)
        } else {
            let init = with(delegator, |d| std::mem::take(&mut d.do_init)).unwrap_or(false);
            if !(init && primed) {
                with(orig, |d| d.at_first_yield = false);
            }
            init
        };
        if do_init && primed {
            return Ok(None);
        }
        let mut fake = Placeholder::new();
        if has_values {
            // The delegated iterator runs "inside" the generator: its
            // frame is current.
            let caller = self.gen_enter(orig, gen, &mut fake);
            with(gen, |d| d.state = GenState::Running);
            let r = self.holding(&[gen, delegator], |vm| {
                vm.with_zend_gen_current(gen, caller, |vm| vm.gen_next_delegated(gen))
            });
            self.gen_leave(orig, gen, caller);
            with(gen, |d| {
                if d.state == GenState::Running {
                    d.state = GenState::Suspended;
                }
            });
            match r {
                Ok(true) => return Ok(None),
                Ok(false) => {}
                Err(Throw::Exception(e)) => {
                    with(gen, |d| {
                        d.values = None;
                        throw_in(d, e);
                    });
                }
                Err(t) => return Err(t),
            }
        }
        let caller = self.gen_enter(orig, gen, &mut fake);
        let r = self.holding(&[gen, delegator], |vm| vm.gen_run(gen, caller));
        self.gen_leave(orig, gen, caller);
        Ok(Some(r))
    }

    /// The caller of `gen`'s frame while it runs for `orig`: the frame
    /// running now, or, when `orig` delegates to `gen`, `fake`, which stands
    /// for `orig` and the generators between the two
    /// (`orig_generator->execute_fake`). Their frames are linked only when a
    /// walk over the frames comes by ([`delegating_frames`]).
    /// [`Vm::gen_leave`] ends it.
    fn gen_enter(&mut self, orig: &Obj, gen: &Obj, fake: &mut Placeholder) -> *mut ExecuteData {
        let resumer = self.current_execute_data;
        if Obj::ptr_eq(orig, gen) {
            return resumer;
        }
        let target = gen.downgrade();
        with(orig, |d| d.resuming.push(target));
        fake.stand_for(orig, resumer)
    }

    /// Ends the run [`Vm::gen_enter`] gave `caller` for.
    fn gen_leave(&mut self, orig: &Obj, gen: &Obj, caller: *mut ExecuteData) {
        if caller != self.current_execute_data {
            with(orig, |d| done_resuming(&mut d.resuming, gen));
        }
    }

    /// `zend_generator_ensure_initialized`.
    fn gen_ensure_initialized(&mut self, g: &Obj) -> VmResult<()> {
        let need = with(g, |d| {
            d.value.is_none() && d.state != GenState::Finished && d.parent.is_none()
        })
        .unwrap_or(false);
        if need {
            self.gen_resume(g)?;
            with(g, |d| d.at_first_yield = true);
        }
        Ok(())
    }

    /// `Generator::next()` (also used by `foreach`).
    pub(crate) fn gen_next(&mut self, g: &Obj) -> VmResult<()> {
        match self.gen_step(g)? {
            Stepped::Item(_) | Stepped::Other => Ok(()),
            Stepped::No => {
                self.gen_ensure_initialized(g)?;
                self.gen_resume(g)
            }
        }
    }

    /// `Generator::send()` with a borrowed argument slot (from the direct
    /// method call path): clones/derefs `arg` only when needed.
    #[inline]
    pub(crate) fn gen_send_arg(&mut self, g: &Obj, arg: &Value) -> VmResult<Value> {
        if !self.observer.enabled {
            // SAFETY: `g` is a live `Generator` held by the caller across this call.
            unsafe {
                let d = state_ptr(g);
                if !d.is_null() {
                    if (*d).state == GenState::Yielded {
                        if let (Some(t), Some(zf)) = ((*d).send_target, (*d).zf.as_ref()) {
                            let p = crate::zend_execute::frame_var(zf.ex, t);
                            drop(std::ptr::replace(p, arg.deref()));
                        }
                        (*d).at_first_yield = false;
                        let r = self.gen_continue(d, self.current_execute_data);
                        if (*d).state == GenState::Yielded && r.is_ok() {
                            return Ok((*d).value.clone().unwrap_or_default().deref());
                        }
                        if (*d).state == GenState::Finished
                            && r.is_ok()
                            && self.zend_gen_threw.is_none()
                        {
                            return Ok(Value::Null);
                        }
                        self.gen_step_ended(g, g, r)?;
                        return self.gen_send_result(g);
                    }
                    if (*d).state == GenState::Finished && (*d).parent.is_none() {
                        return Ok(Value::Null);
                    }
                }
            }
        }
        self.gen_send_slow(g, arg.deref())
    }

    /// `Generator::send()`.
    pub(crate) fn gen_send(&mut self, g: &Obj, v: Value) -> VmResult<Value> {
        if !self.observer.enabled {
            // SAFETY: `g` is a live `Generator` held by the caller across this call.
            unsafe {
                let d = state_ptr(g);
                if !d.is_null() {
                    if (*d).state == GenState::Yielded {
                        if let (Some(t), Some(zf)) = ((*d).send_target, (*d).zf.as_ref()) {
                            let p = crate::zend_execute::frame_var(zf.ex, t);
                            drop(std::ptr::replace(p, v));
                        } else {
                            drop(v);
                        }
                        (*d).at_first_yield = false;
                        let r = self.gen_continue(d, self.current_execute_data);
                        if (*d).state == GenState::Yielded && r.is_ok() {
                            return Ok((*d).value.clone().unwrap_or_default().deref());
                        }
                        if (*d).state == GenState::Finished
                            && r.is_ok()
                            && self.zend_gen_threw.is_none()
                        {
                            return Ok(Value::Null);
                        }
                        self.gen_step_ended(g, g, r)?;
                        return self.gen_send_result(g);
                    }
                    if (*d).state == GenState::Finished && (*d).parent.is_none() {
                        drop(v);
                        return Ok(Value::Null);
                    }
                }
            }
        }
        self.gen_send_slow(g, v)
    }

    /// Slow path of [`Self::gen_send`] for unstarted, delegating, running,
    /// or observer-monitored generators.
    #[cold]
    #[inline(never)]
    fn gen_send_slow(&mut self, g: &Obj, v: Value) -> VmResult<Value> {
        self.gen_ensure_initialized(g)?;
        if finished(g) {
            return Ok(Value::Null);
        }
        let root = self.gen_get_current(g)?;
        with(&root, |d| {
            if d.state != GenState::Running {
                if let (Some(t), Some(zf)) = (d.send_target, d.zf.as_ref()) {
                    // `ZVAL_COPY(generator->send_target, value)`.
                    // SAFETY: the suspended frame's variable the yield set.
                    unsafe {
                        let p = crate::zend_execute::frame_var(zf.ex, t);
                        drop(std::ptr::replace(p, v));
                    }
                }
            }
        });
        self.gen_resume(g)?;
        self.gen_send_result(g)
    }

    /// Reads the yielded value after [`Self::gen_send`] resumed a generator.
    #[inline]
    fn gen_send_result(&mut self, g: &Obj) -> VmResult<Value> {
        let root = self.gen_get_current(g)?;
        if finished(g) {
            return Ok(Value::Null);
        }
        Ok(with(&root, |d| d.value.clone())
            .flatten()
            .unwrap_or_default()
            .deref())
    }

    /// `Generator::next()` for the common step: `g`, or the generator it
    /// delegates to, itself or through others, is suspended at a plain
    /// `yield` ([`GenState::Yielded`]). `zend_generator_resume` comes down
    /// to one run of that one's frame then.
    #[inline]
    pub(crate) fn gen_step(&mut self, g: &Obj) -> VmResult<Stepped> {
        if self.observer.enabled || self.resumed_by_builtin() {
            // (`gen_run` tells the observer of the run's end; `gen_resume`
            // shows the builtin's frame.)
            return Ok(Stepped::No);
        }
        // SAFETY: a generator, which the caller holds during the run.
        unsafe {
            let d = state_ptr(g);
            if d.is_null() {
                return Ok(Stepped::No);
            }
            if (*d).state != GenState::Yielded {
                if (*d).parent.is_some() {
                    return self.gen_step_delegated(g, d);
                }
                return Ok(Stepped::No);
            }
            (*d).at_first_yield = false;
            let r = self.gen_continue(d, self.current_execute_data);
            if (*d).state == GenState::Yielded && r.is_ok() {
                return Ok(Stepped::Item(d));
            }
            self.gen_step_ended(g, g, r)
        }
    }

    /// One run of the frame of the generator `d` is the state of, suspended
    /// at a plain `yield`, called from `caller` ([`Vm::gen_enter`]).
    ///
    /// # Safety
    /// The generator is held during the run.
    #[inline(always)]
    unsafe fn gen_continue(&mut self, d: *mut GenData, caller: *mut ExecuteData) -> VmResult<()> {
        // SAFETY: the caller's; a suspended generator has its frame, and
        // keeps it while it has not finished.
        unsafe {
            let Some(gex) = (*d).zf.as_ref().map(|zf| zf.ex) else {
                return Ok(());
            };
            (*d).state = GenState::Running;
            let r = crate::zend_execute::zend_generator_continue(self, gex, caller);
            if (*d).state != GenState::Finished && !(*gex).call.is_null() {
                std::hint::cold_path();
                freeze_calls(&mut *d, self.vm_stack);
            }
            r
        }
    }

    /// [`Vm::gen_step`]'s run of `root` for `g` that did not end at a plain
    /// `yield`: the general loop goes on from there.
    #[cold]
    #[inline(never)]
    fn gen_step_ended(&mut self, g: &Obj, root: &Obj, r: VmResult<()>) -> VmResult<Stepped> {
        // (What a destructor threw at its return: see
        // [`crate::zend_execute::zend_generator_continue`].)
        let r = self.zend_gen_threw.take().map_or(r, Err);
        if r.is_err() && state(root) != GenState::Finished {
            // (Exit or a fatal error: the frame unwound.)
            close(root);
            self.free_closed_gen_frames();
        }
        self.gen_resume_loop(g, root.clone(), Some(r))?;
        Ok(Stepped::Other)
    }

    /// [`Vm::gen_step`] of a generator `g`, of state `l`, that delegates.
    ///
    /// # Safety
    /// `l` is the state of `g`, which the caller holds during the run.
    #[inline(never)]
    unsafe fn gen_step_delegated(&mut self, g: &Obj, l: *mut GenData) -> VmResult<Stepped> {
        let Some(root) = current_root(g) else {
            return Ok(Stepped::No);
        };
        // SAFETY: the caller's; `root` is held here during its run, and by
        // what delegates to it as long as it has not finished.
        unsafe {
            let d = state_ptr(&root);
            if d.is_null() || (*d).state != GenState::Yielded || (*l).do_init {
                return Ok(Stepped::No);
            }
            (*l).at_first_yield = false;
            // ([`Vm::gen_enter`].)
            let mut fake = Placeholder::new();
            let caller = fake.stand_for(g, self.current_execute_data);
            (*l).resuming.push(root.downgrade());
            let r = self.holding(&[&root], |vm| vm.gen_continue(d, caller));
            done_resuming(&mut (*l).resuming, &root);
            if (*d).state == GenState::Yielded && r.is_ok() && (*l).parent.is_some() {
                return Ok(Stepped::Item(d));
            }
            self.gen_step_ended(g, &root, r)
        }
    }

    /// One `foreach` step over a generator: `next()` when `advance`, then
    /// the current key and value (as [`Vm::gen_current`]), or `None` once
    /// it is no longer valid (as [`Vm::gen_valid`]).
    pub(crate) fn gen_fetch(&mut self, g: &Obj, advance: bool) -> VmResult<Option<(Value, Value)>> {
        if advance {
            match self.gen_step(g)? {
                // SAFETY: the state of the generator `g` exposes, which `g`
                // holds.
                Stepped::Item(d) => return Ok(Some(unsafe { (*d).item(true) })),
                Stepped::Other => {}
                Stepped::No => self.gen_next(g)?,
            }
        }
        // Without a delegation parent and with a current value (or
        // finished), `gen_valid` and `gen_current` neither initialise nor
        // switch to another generator: read the state directly.
        let (own, delegating) = with(g, |d| {
            if d.parent.is_some() {
                return (None, true);
            }
            if d.value.is_none() && d.state != GenState::Finished {
                return (None, false);
            }
            let own = (d.state != GenState::Finished).then(|| {
                (
                    d.key.clone().unwrap_or_default().deref(),
                    d.value.clone().unwrap_or_default(),
                )
            });
            (Some(own), false)
        })
        .unwrap_or_default();
        if let Some(r) = own {
            return Ok(r);
        }
        if delegating {
            // `gen_valid` and `gen_current` of a delegating generator
            // (nothing to initialise): the generator it exposes looked up
            // once.
            let root = self.gen_get_current(g)?;
            if finished(g) {
                return Ok(None);
            }
            return Ok(with(&root, |d| {
                (
                    d.key.clone().unwrap_or_default().deref(),
                    d.value.clone().unwrap_or_default(),
                )
            }));
        }
        if !self.gen_valid(g)? {
            return Ok(None);
        }
        self.gen_current(g).map(Some)
    }

    /// `zend_generator_iterator_get_data` for `ZEND_FE_FETCH_RW`, whose
    /// `ZVAL_MAKE_REF_EX` makes the zval it returns a reference in place:
    /// the current value of the generator running for `g`, now a reference
    /// the loop variable and `current()` share.
    pub(crate) fn gen_current_ref(&mut self, g: &Obj) -> VmResult<Value> {
        let root = self.gen_get_current(g)?;
        Ok(with(&root, |d| {
            d.value.as_mut().map(|v| {
                if !v.is_reference() {
                    let inner = std::mem::take(v);
                    *v = Value::Reference(php_runtime::PhpRef::new(inner));
                }
                v.clone()
            })
        })
        .flatten()
        .unwrap_or_default())
    }

    /// Whether a generator has a current element (starting it if needed).
    pub(crate) fn gen_valid(&mut self, g: &Obj) -> VmResult<bool> {
        // Started and delegating to nothing: its own state says.
        let (own, delegating) = with(g, |d| {
            let own = (d.parent.is_none() && (d.value.is_some() || d.state == GenState::Finished))
                .then_some(d.state != GenState::Finished);
            (own, d.parent.is_some())
        })
        .unwrap_or_default();
        if let Some(v) = own {
            return Ok(v);
        }
        // (`zend_generator_ensure_initialized` starts only a generator
        // that delegates to nothing.)
        if !delegating {
            self.gen_ensure_initialized(g)?;
        }
        self.gen_get_current(g)?;
        Ok(!finished(g))
    }

    /// Current key and value (the value keeps a yielded reference).
    pub(crate) fn gen_current(&mut self, g: &Obj) -> VmResult<(Value, Value)> {
        // As in `gen_valid`.
        let (own, delegating) = with(g, |d| {
            let own = (d.parent.is_none() && d.state != GenState::Finished && d.value.is_some())
                .then(|| {
                    (
                        d.key.clone().unwrap_or_default().deref(),
                        d.value.clone().unwrap_or_default(),
                    )
                });
            (own, d.parent.is_some())
        })
        .unwrap_or_default();
        if let Some(r) = own {
            return Ok(r);
        }
        if !delegating {
            self.gen_ensure_initialized(g)?;
        }
        let root = self.gen_get_current(g)?;
        if finished(g) {
            return Ok((Value::Null, Value::Null));
        }
        Ok(with(&root, |d| {
            (
                d.key.clone().unwrap_or_default().deref(),
                d.value.clone().unwrap_or_default(),
            )
        })
        .unwrap_or_default())
    }

    /// `Generator::rewind()` / `foreach` rewind.
    pub(crate) fn gen_rewind(&mut self, g: &Obj) -> VmResult<()> {
        self.gen_ensure_initialized(g)?;
        if !with(g, |d| d.at_first_yield).unwrap_or(false) {
            return Err(self.make_throw(
                "Exception",
                "Cannot rewind a generator that was already run",
            ));
        }
        Ok(())
    }

    /// Whether a generator is finished.
    #[allow(clippy::unused_self)] // method form used by the foreach code
    pub(crate) fn gen_finished(&self, g: &Obj) -> bool {
        finished(g)
    }

    /// `Generator::throw()`.
    fn gen_throw(&mut self, g: &Obj, e: Obj) -> VmResult<Value> {
        self.gen_ensure_initialized(g)?;
        if finished(g) {
            return Err(Throw::Exception(e));
        }
        let root = self.gen_get_current(g)?;
        if state(&root) == GenState::Running {
            return Err(self.make_throw("Error", "Cannot resume an already running generator"));
        }
        // The delegated values are released in the generator's context,
        // once its frame is current ([`Vm::gen_run`]).
        with(&root, |d| throw_in(d, e));
        self.gen_resume(g)?;
        let root = self.gen_get_current(g)?;
        if finished(g) {
            return Ok(Value::Null);
        }
        Ok(with(&root, |d| d.value.clone())
            .flatten()
            .unwrap_or_default()
            .deref())
    }

    /// `zend_generator_dtor_storage`: runs pending `finally` blocks of a
    /// suspended generator that is being destroyed.
    fn gen_destroy(&mut self, g: &Obj) -> VmResult<()> {
        // Executing (possibly suspended inside a fiber): the frames are
        // unwound with their owner; only forbid yielding from `finally`.
        if on_running_path(g) {
            with(g, |d| d.forced_close = true);
            return Ok(());
        }
        with(g, |d| d.values = None);
        // A generator delegated to keeps running for its other children.
        for c in children_of(g) {
            detach(&c);
        }
        // Releasing the delegate destroys it first when this was its last
        // reference (`OBJ_RELEASE(&parent->std)`).
        if let Some(p) = parent_of(g) {
            detach(g);
            if (p.refcount() as usize) == 1 {
                self.gen_destroy(&p)?;
            }
        }
        // A frame on C's ops: the `finally` around the op it is suspended
        // at is run by resuming the frame there, with no exception
        // (`ZEND_GENERATOR_FORCED_CLOSE`: a `yield` in it throws); its
        // `ZEND_FAST_RET` goes on to the enclosing ones and leaves the
        // frame. An exception the `finally` throws is the destroy's.
        if with(g, |d| d.zf.is_some()).unwrap_or(false) {
            let mut zf = with(g, |d| d.zf.take()).flatten();
            let enter = match zf.as_mut() {
                // SAFETY: the generator is not running: its frame is
                // suspended.
                Some(zf) => unsafe { zf.enter_finally_for_close(self) },
                None => false,
            };
            with(g, |d| {
                d.zf = zf;
                if enter {
                    d.forced_close = true;
                    d.pending_exc = None;
                }
            });
            let r = if enter {
                // (A throw in flight is put aside while the block runs and
                // the frame is left.)
                let was = std::mem::take(&mut self.unwinding);
                let mut r = if self.resumed_by_builtin() {
                    self.in_builtins_frames(|vm| vm.gen_run(g, vm.current_execute_data))
                } else {
                    self.gen_run(g, self.current_execute_data)
                };
                if crate::object::has_pending_destructors() {
                    r = self.run_due_after(r);
                }
                self.unwinding = was;
                r
            } else {
                Ok(())
            };
            close(g);
            self.free_closed_gen_frames();
            return r;
        }
        close(g);
        Ok(())
    }
}

fn gen_obj(a: &Args) -> Obj {
    a.this_obj()
}

/// The generator a method was called on, borrowed: no handle of its own
/// on the native stack (a generator resumed from a fiber that suspends
/// inside it would otherwise hold one the collector cannot see).
/// Zero-argument `Generator` getters answered straight from inline `GenData`
/// when the generator is suspended at a plain `yield` (`GenState::Yielded`) or
/// finished without a delegation parent (unstarted, delegating, running, and
/// suspended-with-pending-state generators return `None` to take the full path).
/// Direct VM method handler for `Generator::send` and `Generator::next`
/// (skips `Args` construction and parameter-mask checks while preserving the
/// `ExecuteData` call frame for `debug_backtrace()`).
pub(crate) type DirectMcallFn = fn(&mut Vm, &Obj, &[Value]) -> Option<VmResult<Value>>;

pub(crate) fn direct_mcall(class: &[u8], method: &[u8]) -> Option<DirectMcallFn> {
    if class != b"Generator" {
        return None;
    }
    Some(match method {
        b"send" => mcall_gen_send,
        b"next" => mcall_gen_next,
        _ => return None,
    })
}

fn mcall_gen_send(vm: &mut Vm, g: &Obj, args: &[Value]) -> Option<VmResult<Value>> {
    let [arg] = args else {
        return None;
    };
    if arg.is_undef() {
        return None;
    }
    Some(vm.gen_send_arg(g, arg))
}

fn mcall_gen_next(vm: &mut Vm, g: &Obj, args: &[Value]) -> Option<VmResult<Value>> {
    if !args.is_empty() {
        return None;
    }
    Some(vm.gen_next(g).map(|()| Value::Null))
}

pub(crate) fn quick_method(class: &[u8], method: &[u8]) -> Option<crate::ext::QuickMethodFn> {
    if class != b"Generator" {
        return None;
    }
    Some(match method {
        b"valid" => quick_valid,
        b"current" => quick_current,
        b"key" => quick_key,
        _ => return None,
    })
}

fn quick_valid(o: &Obj) -> Option<Value> {
    // SAFETY: `o` is a live `Generator` held by the caller.
    let d = unsafe { state_ptr(o) };
    if d.is_null() {
        return None;
    }
    // SAFETY: `d` is the generator's inline `GenData`, read-only here.
    unsafe {
        match (*d).state {
            GenState::Yielded => Some(Value::Bool(true)),
            GenState::Finished if (*d).parent.is_none() => Some(Value::Bool(false)),
            _ => None,
        }
    }
}

fn quick_current(o: &Obj) -> Option<Value> {
    // SAFETY: `o` is a live `Generator` held by the caller.
    let d = unsafe { state_ptr(o) };
    if d.is_null() {
        return None;
    }
    // SAFETY: `d` is the generator's inline `GenData`, read-only here.
    unsafe {
        match (*d).state {
            GenState::Yielded => Some((*d).value.clone().unwrap_or_default().deref()),
            GenState::Finished if (*d).parent.is_none() => Some(Value::Null),
            _ => None,
        }
    }
}

fn quick_key(o: &Obj) -> Option<Value> {
    // SAFETY: `o` is a live `Generator` held by the caller.
    let d = unsafe { state_ptr(o) };
    if d.is_null() {
        return None;
    }
    // SAFETY: `d` is the generator's inline `GenData`, read-only here.
    unsafe {
        match (*d).state {
            GenState::Yielded => Some((*d).key.clone().unwrap_or_default().deref()),
            GenState::Finished if (*d).parent.is_none() => Some(Value::Null),
            _ => None,
        }
    }
}

fn gen_ref(a: &Args) -> &Obj {
    a.this
        .as_ref()
        .expect("instance method called without $this")
}

fn g_current(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let g = gen_ref(a);
    Ok(vm.gen_current(g)?.1.deref())
}

fn g_key(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let g = gen_ref(a);
    Ok(vm.gen_current(g)?.0)
}

fn g_next(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let g = gen_ref(a);
    vm.gen_next(g)?;
    Ok(Value::Null)
}

fn g_valid(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let g = gen_ref(a);
    Ok(Value::Bool(vm.gen_valid(g)?))
}

fn g_rewind(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let g = gen_ref(a);
    vm.gen_rewind(g)?;
    Ok(Value::Null)
}

fn g_send(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let g = gen_ref(a);
    let v = a.at(0);
    vm.gen_send(g, v)
}

fn g_throw(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let g = gen_ref(a);
    let Owned::Object(e) = a.at(0).into_owned() else {
        return Ok(Value::Null);
    };
    vm.gen_throw(g, e)
}

fn g_get_return(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let g = gen_obj(a);
    vm.gen_ensure_initialized(&g)?;
    match with(&g, |d| d.ret.clone()).flatten() {
        Some(v) => Ok(v),
        None => Err(vm.make_throw(
            "Exception",
            "Cannot get return value of a generator that hasn't returned",
        )),
    }
}

#[allow(clippy::unnecessary_wraps)] // builtin signature
fn g_debug_info(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let g = gen_obj(a);
    let func = with(&g, |d| d.func).unwrap_or(std::ptr::null());
    // SAFETY: a function lives as long as the request, a closure's copy as
    // long as the closure, which the generator holds.
    let name = unsafe { func.as_ref() }.map_or_else(ZStr::empty, |oa| {
        let class = oa.scope_lc.as_ref();
        match class.and_then(|lc| vm.classes.get(lc.as_slice())) {
            Some(c) => ZStr::from([c.name.as_bytes(), b"::", oa.function_name.as_bytes()].concat()),
            None => oa.function_name.clone(),
        }
    });
    let mut t = HashTable::new();
    t.insert(ArrayKey::Str(ZStr::from("function")), Value::Str(name));
    Ok(Value::Array(ZArray::from_table(t)))
}

/// The `dtor_obj` handler.
fn g_destruct(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let g = gen_obj(a);
    // php-src destroys without a call frame: the generator appears called
    // from the code that released it (or from internal code at shutdown).
    let own = vm.frames.pop_box();
    let hidden = vm.frames.is_empty();
    if hidden {
        vm.frames
            .push(Frame::new(vm.empty_code.clone(), FrameKind::Builtin));
    }
    let r = vm.gen_destroy(&g);
    if hidden {
        vm.frames.pop();
    }
    if let Some(f) = own {
        vm.frames.push_box(f);
    }
    r.map(|()| Value::Null)
}

/// Registers the `Generator` and `ClosedGeneratorException` classes.
pub(crate) fn register(vm: &mut Vm) {
    ClassBuilder::new("Generator")
        .flags(
            cflags::FINAL
                | cflags::NO_NEW
                | cflags::NOT_SERIALIZABLE
                | cflags::NO_CLONE
                | cflags::NO_DYNAMIC_PROPERTIES,
        )
        .internal(InternalKind::Generator)
        .implements(vm, &["Iterator"])
        .method("rewind(): void", flags::PUBLIC, g_rewind)
        .method("valid(): bool", flags::PUBLIC, g_valid)
        .method("current(): mixed", flags::PUBLIC, g_current)
        .method("key(): mixed", flags::PUBLIC, g_key)
        .method("next(): void", flags::PUBLIC, g_next)
        .method("send(mixed $value): mixed", flags::PUBLIC, g_send)
        .method("throw(Throwable $exception): mixed", flags::PUBLIC, g_throw)
        .method("getReturn(): mixed", flags::PUBLIC, g_get_return)
        .method("__debugInfo(): array", flags::PUBLIC, g_debug_info)
        // The `dtor_obj` handler (php-src has no such method).
        .method("__destruct(): void", flags::PUBLIC, g_destruct)
        .hooks(crate::ext::ClassHooks {
            get_iterator: Some(gen_get_iterator),
            ..Default::default()
        })
        .register(vm);
    if vm.find_class(b"ClosedGeneratorException").is_none() {
        ClassBuilder::new("ClosedGeneratorException")
            .extends(vm, "Exception")
            .register(vm);
    }
}

/// `zend_generator_iterator_funcs`: drives a generator from native code
/// (SPL's iterator_* functions) without PHP-level method frames.
struct GenIter(Obj);

impl crate::ext::NativeIterator for GenIter {
    fn gc_object(&self) -> Option<&Obj> {
        Some(&self.0)
    }
    fn rewind(&mut self, vm: &mut Vm) -> VmResult<()> {
        vm.gen_rewind(&self.0)
    }
    fn valid(&mut self, vm: &mut Vm) -> VmResult<bool> {
        vm.gen_valid(&self.0)
    }
    fn current(&mut self, vm: &mut Vm) -> VmResult<Value> {
        Ok(vm.gen_current(&self.0)?.1)
    }
    fn key(&mut self, vm: &mut Vm) -> VmResult<Value> {
        Ok(vm.gen_current(&self.0)?.0)
    }
    fn next(&mut self, vm: &mut Vm) -> VmResult<()> {
        vm.gen_next(&self.0)
    }
}

/// `zend_generator_get_iterator`.
fn gen_get_iterator(
    vm: &mut Vm,
    o: &Obj,
    by_ref: bool,
) -> VmResult<Box<dyn crate::ext::NativeIterator>> {
    if vm.gen_finished(o) {
        return Err(vm.make_throw("Exception", "Cannot traverse an already closed generator"));
    }
    if by_ref && !with(o, |d| yields_by_ref(d)).unwrap_or(false) {
        return Err(vm.make_throw(
            "Exception",
            "You can only iterate a generator by-reference if it declared that it yields by-reference",
        ));
    }
    Ok(Box::new(GenIter(o.clone())))
}
