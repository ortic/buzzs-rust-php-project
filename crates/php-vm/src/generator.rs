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
use php_runtime::Owned;
use php_runtime::{ArrayKey, HashTable, Obj, Value, ZArray, ZStr};
use std::cell::Cell;

/// Generator state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GenState {
    /// Created, not yet started.
    Created,
    /// Suspended at a `yield` or `yield from`.
    Suspended,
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
    /// The suspended frame (`None` while running or once finished).
    pub frame: Option<Box<Frame>>,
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
    children: Vec<php_runtime::ObjWeak>,
    /// Cached root and the tree epoch it was computed in.
    root: Option<(php_runtime::ObjWeak, u64)>,
    /// `ZEND_GENERATOR_DO_INIT`.
    do_init: bool,
    /// `ZEND_GENERATOR_AT_FIRST_YIELD`.
    at_first_yield: bool,
    /// `ZEND_GENERATOR_FORCED_CLOSE`.
    forced_close: bool,
    /// Exception to throw at the suspension point on the next resume.
    pending_exc: Option<Obj>,
    /// The frame is on the VM stack below a running delegate (for
    /// backtraces), not in `frame`.
    lent: bool,
    /// Function name for `__debugInfo()`.
    func_name: ZStr,
    /// The closure a closure's generator runs (`generator->func`): kept
    /// until the generator object is freed, not just while its frame
    /// lives (`zend_generator_free_storage`).
    pub(crate) closure: Option<Obj>,
    /// While the frame runs: the released frame whose place it took on
    /// the stack (`FrameStack::push_boxed`), which goes back there at the
    /// next `yield` or at the return. It holds no value.
    spare: Option<Box<Frame>>,
    /// The generator's frame on C's ops (`generator->execute_data`), for a
    /// function compiled to them (instead of `frame`).
    pub(crate) zf: Option<crate::zend_execute::ZendGenFrame>,
}

thread_local! {
    /// Bumped whenever a delegation link is removed, invalidating cached
    /// roots.
    static EPOCH: Cell<u64> = const { Cell::new(0) };
    /// The unwind markers `gen_destroy` throws into the generators it is
    /// force-closing (innermost last).
    static CLOSE_MARKERS: std::cell::RefCell<Vec<Obj>> =
        const { std::cell::RefCell::new(Vec::new()) };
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

fn with<R>(g: &Obj, f: impl FnOnce(&mut GenData) -> R) -> Option<R> {
    object::internal::<GenData, R>(g, f)
}

/// The closure a closure's generator on C's ops runs: held by the
/// generator object.
pub(crate) fn set_closure(g: &Obj, c: Obj) {
    let _ = with(g, |d| d.closure = Some(c));
}

/// Whether the generator's function yields by reference (declared
/// `function &`): the old frame's function, or the op array of a frame on
/// C's ops.
pub(crate) fn yields_by_ref(d: &GenData) -> bool {
    if let Some(zf) = &d.zf {
        return zf.returns_ref();
    }
    d.frame
        .as_ref()
        .and_then(|f| f.ufunc())
        .is_some_and(|u| u.flags & flags::RETURN_REF != 0)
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
    with(g, |d| {
        d.children
            .iter()
            .filter_map(php_runtime::ObjWeak::upgrade)
            .collect()
    })
    .unwrap_or_default()
}

fn remove_child(parent: &Obj, child: &Obj) {
    let target = child.downgrade();
    with(parent, |d| {
        d.children
            .retain(|w| !php_runtime::ObjWeak::ptr_eq(w, &target) && w.strong_count() > 0);
    });
}

/// Removes `g` from its parent's children and clears its parent link.
fn detach(g: &Obj) {
    if let Some(p) = with(g, |d| d.parent.take()).flatten() {
        remove_child(&p, g);
        bump_epoch();
    }
}

/// The root of `g`'s delegation tree, without updating anything.
fn root_of(g: &Obj) -> Obj {
    let mut root = g.clone();
    while let Some(p) = parent_of(&root) {
        root = p;
    }
    root
}

/// Closes a generator whose frame is gone (`zend_generator_close`).
fn close(g: &Obj) {
    with(g, |d| {
        d.state = GenState::Finished;
        // The frame's variables are released: those that stay referenced
        // become possible roots (`zend_generator_close`).
        if let Some(f) = &d.frame {
            crate::gc::root_frame(f);
        }
        d.frame = None;
        if let Some(zf) = d.zf.take() {
            ZF_CLOSED.with(|z| z.borrow_mut().push(zf));
        }
        d.spare = None;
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
            && !d.lent
            && d.parent.is_none()
            && d.children.is_empty()
            && d.frame.as_ref().is_none_or(|f| f.calls().is_empty())
    })
    .unwrap_or(false);
    if simple {
        close(g);
    }
    simple
}

/// `ZEND_GENERATOR_FORCED_CLOSE`.
pub(crate) fn is_forced_close(g: &Obj) -> bool {
    with(g, |d| d.forced_close).unwrap_or(false)
}

/// `ZEND_YIELD` on C's ops: the value and key (or the next integer key)
/// and the send target (a variable of the frame) stored; suspended.
pub(crate) fn zend_yielded(g: &Obj, value: Value, key: Option<Value>, send_target: Option<u32>) {
    let old = with(g, |d| {
        let ok = match key {
            Some(k) => {
                if let Some(i) = k.as_int() {
                    if i > d.largest_key {
                        d.largest_key = i;
                    }
                }
                d.key.replace(k)
            }
            None => {
                d.largest_key += 1;
                d.key.replace(Value::Int(d.largest_key))
            }
        };
        let ov = d.value.replace(value);
        d.send_target = send_target;
        d.yield_from = None;
        d.state = GenState::Suspended;
        (ok, ov)
    });
    drop(old);
}

/// Marks a generator as finished (its frame was unwound by an exception).
pub(crate) fn mark_finished(g: &Obj) {
    close(g);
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
        let func_name = match oa
            .scope_lc
            .as_ref()
            .and_then(|lc| self.classes.get(lc.as_slice()))
        {
            Some(c) => {
                let mut n = c.name.as_bytes().to_vec();
                n.extend_from_slice(b"::");
                n.extend_from_slice(oa.function_name.as_bytes());
                ZStr::from(n)
            }
            None => oa.function_name.clone(),
        };
        let cls = self.find_class(b"Generator").expect("Generator class");
        // In the object's own block, as `zend_generator` is.
        object::new_native_object(
            cls,
            GenData {
                frame: None,
                state: GenState::Created,
                key: None,
                value: None,
                largest_key: -1,
                send_target: None,
                ret: None,
                values: None,
                yield_from: None,
                parent: None,
                children: Vec::new(),
                root: None,
                do_init: false,
                at_first_yield: false,
                forced_close: false,
                pending_exc: None,
                lent: false,
                func_name,
                closure: None,
                spare: None,
                zf: Some(zf),
            },
            true,
        )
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
                with(&o, |d| d.children.push(weak));
                with(g, |d| {
                    d.parent = Some(o.clone());
                    d.do_init = true;
                });
            }
            Owned::Object(o) if self.instance_of(&o, b"traversable") => {
                let it = self.get_iterator(&o)?;
                self.call_method_name(&it, "rewind", Vec::new())?;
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
        let now = epoch();
        let (parent, cached) = with(g, |d| {
            let cached = match (&d.parent, &d.root) {
                (Some(_), Some((w, e))) if *e == now => w.upgrade(),
                _ => None,
            };
            (d.parent.clone(), cached)
        })
        .unwrap_or_default();
        let Some(parent) = parent else {
            return Ok(g.clone());
        };
        // The root found last, still running its own code: the answer.
        if let Some(root) = &cached {
            if with(root, |d| {
                d.parent.is_none() && d.state != GenState::Finished
            }) == Some(true)
            {
                return Ok(cached.unwrap_or(parent));
            }
        }
        let mut root = cached.unwrap_or(parent);
        while let Some(p) = parent_of(&root) {
            root = p;
        }
        let w = root.downgrade();
        with(g, |d| d.root = Some((w, now)));
        if !finished(&root) {
            return Ok(root);
        }
        self.gen_update_current(g, &root, false)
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
            let ch = children_of(&cur);
            if ch.len() != 1 {
                break;
            }
            cur = ch[0].clone();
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
        let at_yield_from = with(&new_root, |d| d.yield_from).flatten();
        let mut closed_exc = None;
        if !exception_pending {
            if let Some(YieldFrom { dst }) = at_yield_from {
                let ret = with(&new_parent, |d| d.ret.clone()).flatten();
                if let Some(r) = ret {
                    let pv = with(&new_parent, |d| d.value.clone()).flatten();
                    with(&new_root, |d| {
                        if pv.is_some() {
                            d.value = pv;
                        }
                        if let (Some(t), Some(f)) = (dst, d.frame.as_mut()) {
                            f.slots.tmps_mut()[t as usize] = r;
                        } else if let (Some(t), Some(zf)) = (dst, d.zf.as_ref()) {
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
                    closed_exc = Some(self.gen_exception_in(
                        &new_root,
                        "ClosedGeneratorException",
                        "Generator yielded from aborted, no return value available",
                    )?);
                }
            }
        }
        detach(&new_root);
        let w = new_root.downgrade();
        let now = epoch();
        with(g, |d| d.root = Some((w, now)));
        if let Some(e) = closed_exc {
            with(&new_root, |d| d.pending_exc = Some(e));
            if state(old_root) != GenState::Running {
                self.gen_resume(g)?;
                return self.gen_get_current(g);
            }
        }
        Ok(new_root)
    }

    /// Creates an exception as if thrown inside `g`'s frame.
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

    /// Runs `f` with `g`'s frame on C's ops current (linked to the running
    /// code), as `zend_generator_resume` has it while a delegated
    /// iterator runs; without one, just `f`.
    fn with_zend_gen_current<R>(&mut self, g: &Obj, f: impl FnOnce(&mut Vm) -> R) -> R {
        let Some(ex) = with(g, |d| d.zf.as_ref().map(|zf| zf.ex)).flatten() else {
            return f(self);
        };
        let orig = self.current_execute_data;
        let link = std::mem::replace(&mut self.zend_gen_link, std::ptr::null_mut());
        // SAFETY: the generator's suspended frame.
        unsafe { (*ex).prev_execute_data = if link.is_null() { orig } else { link } };
        self.current_execute_data = ex;
        let saved_base = std::mem::replace(&mut self.zend_old_base, self.frames.len());
        let r = f(self);
        self.zend_old_base = saved_base;
        self.current_execute_data = orig;
        // SAFETY: as above.
        unsafe { (*ex).prev_execute_data = std::ptr::null_mut() };
        r
    }

    fn gen_exception_in(&mut self, g: &Obj, class: &str, msg: &str) -> VmResult<Obj> {
        if with(g, |d| d.zf.is_some()).unwrap_or(false) {
            return self.with_zend_gen_current(g, |vm| vm.create_exception(class, msg, 0));
        }
        let frame = with(g, |d| d.frame.take()).flatten();
        let pushed = frame.is_some();
        if let Some(f) = frame {
            self.frames.push_box(f);
        }
        let r = self.create_exception(class, msg, 0);
        if pushed {
            if let Some(f) = self.frames.pop_box() {
                with(g, |d| d.frame = Some(f));
            }
        }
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
                    let (key, val) = (key.to_value(), val.deref());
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
    /// pending exception (if any) at the suspension point first.
    fn gen_run(&mut self, g: &Obj) -> VmResult<()> {
        // A frame on C's ops: `zend_generator_resume`'s `zend_execute_ex`.
        if let Some((gex, exc, values)) = with(g, |d| {
            d.zf.as_ref().map(|zf| {
                d.state = GenState::Running;
                d.yield_from = None;
                let exc = d.pending_exc.take();
                // `zend_generator_throw_exception`: an array or iterator
                // delegated to is released with the exception thrown in.
                let values = if exc.is_some() { d.values.take() } else { None };
                (zf.ex, exc, values)
            })
        })
        .flatten()
        {
            // `zend_generator_restore_call_stack`.
            let stack = self.vm_stack;
            // SAFETY: the suspended frame; the current VM stack.
            with(g, |d| {
                if let Some(zf) = d.zf.as_mut() {
                    unsafe { zf.restore_calls(stack) };
                }
            });
            // SAFETY: the suspended frame the generator owns; it stays
            // while it runs (only its return or unwinding frees it).
            let r = unsafe { crate::zend_execute::zend_generator_execute(self, gex, exc, values) };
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
            // `zend_generator_freeze_call_stack` of a frame that suspended
            // with calls in preparation.
            let stack = self.vm_stack;
            with(g, |d| {
                if let Some(zf) = d.zf.as_mut() {
                    // SAFETY: as above.
                    unsafe { zf.freeze_calls(stack) };
                }
            });
            if r.is_err() && state(g) != GenState::Finished {
                // (Exit or a fatal error: the frame unwound.)
                close(g);
                self.free_closed_gen_frames();
            }
            return r;
        }
        let Some((frame, exc)) = with(g, |d| {
            d.state = GenState::Running;
            d.yield_from = None;
            (d.frame.take(), d.pending_exc.take())
        }) else {
            return Ok(());
        };
        let Some(mut frame) = frame else {
            close(g);
            return exc.map_or(Ok(()), |e| Err(Throw::Exception(e)));
        };
        frame.cold_mut().generator = Some(g.clone());
        let spare = self.frames.push_boxed(frame);
        if spare.is_some() {
            with(g, |d| d.spare = spare);
        }
        self.observer_begin_top();
        let base = self.frames.len() - 1;
        // The generators on C's ops delegating to this one (`gen_lend_chain`):
        // its frames' caller in backtraces (`execute_fake`), as a generator
        // on C's ops is linked to them.
        let link = std::mem::replace(&mut self.zend_gen_link, std::ptr::null_mut());
        let resumer = if link.is_null() {
            None
        } else {
            Some(std::mem::replace(&mut self.current_execute_data, link))
        };
        // `zend_generator_throw_exception`: an array or iterator delegated
        // to is released with the generator's frame current, the
        // exception thrown in first (a destructor's chained to it).
        let exc = match exc {
            Some(e) => match with(g, |d| d.values.take()).flatten() {
                Some(v) => self.release_with_pending(e, v).map(Some),
                None => Ok(Some(e)),
            },
            None => Ok(None),
        };
        let r = match exc {
            Err(t) => Err(t),
            Ok(Some(e)) => match self.handle_exception(e, base) {
                Ok(()) => self.execute(base).map(|_| ()),
                Err(t) => Err(t),
            },
            Ok(None) => self.execute(base).map(|_| ()),
        };
        if let Some(ex) = resumer {
            self.current_execute_data = ex;
        }
        if r.is_err() && state(g) != GenState::Finished {
            // The frame was unwound (exit, fatal error).
            close(g);
        }
        r
    }

    /// Releases `values` while exception `e` is being thrown (the
    /// destructors it queues run now, `zend_objects_destroy_object` with
    /// the exception pending): the exception to throw, a destructor's with
    /// `e` as its innermost `previous`; anything else a destructor raises
    /// (`exit`) instead.
    fn release_with_pending(&mut self, e: Obj, values: Delegate) -> Result<Obj, Throw> {
        drop(values);
        match self.run_pending_destructors() {
            Ok(()) => Ok(e),
            Err(Throw::Exception(n)) => {
                crate::exceptions::chain_previous(&n, &e);
                Ok(n)
            }
            Err(t) => Err(t),
        }
    }

    /// `zend_generator_resume`.
    fn gen_resume(&mut self, orig: &Obj) -> VmResult<()> {
        // The common case in one state access: an undelegated generator
        // suspended at a plain `yield`, with nothing to initialise, no
        // delegated values and no exception to throw in. The general loop
        // below would take exactly these steps (its current generator is
        // `orig` itself and the lent chain is empty).
        let simple = with(orig, |d| {
            let ok = d.parent.is_none()
                && d.state == GenState::Suspended
                && !d.do_init
                && d.values.is_none()
                && d.pending_exc.is_none()
                && (d.frame.is_some() || d.zf.is_some());
            if ok {
                d.at_first_yield = false;
            }
            ok
        })
        .unwrap_or(false);
        if simple {
            self.gen_run(orig)?;
            if finished(orig) || with(orig, |d| d.yield_from.is_none()).unwrap_or(true) {
                return Ok(());
            }
            // Suspended at a `yield from`: carry on as the general loop
            // does after its first run.
        }
        let mut gen = self.gen_get_current(orig)?;
        if finished(&gen) {
            return Ok(());
        }
        let mut delegator = orig.clone();
        loop {
            if state(&gen) == GenState::Running {
                return Err(self.make_throw("Error", "Cannot resume an already running generator"));
            }
            let do_init = with(&delegator, |d| std::mem::take(&mut d.do_init)).unwrap_or(false);
            if do_init {
                let primed =
                    with(&gen, |d| d.value.is_some() && d.pending_exc.is_none()).unwrap_or(false);
                if primed {
                    return Ok(());
                }
            }
            with(orig, |d| d.at_first_yield = false);
            let has_values =
                with(&gen, |d| d.values.is_some() && d.pending_exc.is_none()).unwrap_or(false);
            if has_values {
                // The delegated iterator runs "inside" the generator: its
                // frame (and the `yield from` chain) is current.
                let mut chain = self.gen_lend_chain(orig, &gen);
                let own = with(&gen, |d| {
                    let f = d.frame.take();
                    d.lent = f.is_some();
                    d.state = GenState::Running;
                    f
                })
                .flatten();
                if let Some(f) = own {
                    self.frames.push_box(f);
                    self.observer_begin_top();
                    chain.push(gen.clone());
                }
                let r = self.holding(&[&gen, &delegator], |vm| {
                    vm.with_zend_gen_current(&gen, |vm| vm.gen_next_delegated(&gen))
                });
                self.gen_return_chain(chain, r.as_ref().err());
                with(&gen, |d| {
                    if d.state == GenState::Running {
                        d.state = GenState::Suspended;
                    }
                });
                match r {
                    Ok(true) => return Ok(()),
                    Ok(false) => {}
                    Err(Throw::Exception(e)) => {
                        with(&gen, |d| {
                            d.values = None;
                            d.pending_exc = Some(e);
                        });
                    }
                    Err(t) => return Err(t),
                }
            }
            let chain = self.gen_lend_chain(orig, &gen);
            let r = self.holding(&[&gen, &delegator], |vm| vm.gen_run(&gen));
            self.gen_return_chain(chain, r.as_ref().err());
            match r {
                Ok(()) => {}
                Err(Throw::Exception(e)) => {
                    if Obj::ptr_eq(&gen, orig) {
                        return Err(Throw::Exception(e));
                    }
                    // Rethrow into the generator that delegated to it.
                    let next = match parent_of(orig) {
                        Some(_) => {
                            let root = root_of(orig);
                            if finished(&root) {
                                self.gen_update_current(orig, &root, true)?
                            } else {
                                root
                            }
                        }
                        None => orig.clone(),
                    };
                    if finished(&next) {
                        return Err(Throw::Exception(e));
                    }
                    with(&next, |d| {
                        d.values = None;
                        d.pending_exc = Some(e);
                    });
                    gen = next;
                    delegator = orig.clone();
                    continue;
                }
                Err(t) => return Err(t),
            }
            if !finished(&gen) && with(&gen, |d| d.yield_from.is_some()).unwrap_or(false) {
                delegator = gen.clone();
                gen = self.gen_get_current(orig)?;
                continue;
            }
            if !Obj::ptr_eq(&gen, orig)
                && finished(&gen)
                && with(&gen, |d| d.ret.is_some()).unwrap_or(false)
            {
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

    /// Pushes the suspended frames of the generators delegating from
    /// `leaf` down to `root` (exclusive), so that backtraces show the
    /// `yield from` chain as php-src's placeholder frames do.
    fn gen_lend_chain(&mut self, leaf: &Obj, root: &Obj) -> Vec<Obj> {
        // Bounded: deep delegation chains (recursive `yield from`) would
        // make every resumption linear in the depth.
        const MAX_LENT: usize = 64;
        let mut chain = Vec::new();
        let mut cur = leaf.clone();
        while !Obj::ptr_eq(&cur, root) {
            if chain.len() == MAX_LENT {
                {
                    self.zend_lent.push(Vec::new());
                    return Vec::new();
                }
            }
            chain.push(cur.clone());
            match parent_of(&cur) {
                Some(p) => cur = p,
                None => return Vec::new(),
            }
        }
        let mut lent = Vec::new();
        // Frames on C's ops chain from the resumer through each delegating
        // generator to the one that runs.
        let mut link = self.current_execute_data;
        let mut linked = Vec::new();
        for g in chain {
            let frame = with(&g, |d| {
                let f = d.frame.take();
                d.lent = f.is_some();
                if let Some(zf) = d.zf.as_ref() {
                    // SAFETY: the delegating generator's suspended frame.
                    unsafe { (*zf.ex).prev_execute_data = link };
                    link = zf.ex;
                    linked.push(zf.ex);
                    d.lent = true;
                }
                f
            })
            .flatten();
            if let Some(f) = frame {
                // Placeholders only: observers see the leaf generator
                // run, not the ones delegating to it.
                self.frames.push_box(f);
                lent.push(g);
            }
        }
        if !linked.is_empty() {
            self.zend_gen_link = link;
        }
        self.zend_lent.push(linked);
        lent
    }

    /// Takes back the frames lent by [`Vm::gen_lend_chain`].
    fn gen_return_chain(&mut self, lent: Vec<Obj>, thrown: Option<&Throw>) {
        self.zend_gen_link = std::ptr::null_mut();
        // The delegating generators' frames on C's ops: unlinked (each
        // still owned by its generator: a delegating generator is held by
        // the one delegating to it, or by the resumer).
        for ex in self.zend_lent.pop().unwrap_or_default() {
            // SAFETY: as above.
            unsafe {
                (*ex).prev_execute_data = std::ptr::null_mut();
                if let Some(g) = crate::zend_execute::running_generator_of(ex) {
                    with(g, |d| d.lent = false);
                }
            }
        }
        for g in lent.into_iter().rev() {
            if self.observer.enabled && !self.frames.is_empty() {
                let value = with(&g, |d| d.value.clone()).flatten();
                self.observer_end_frame(self.frames.len() - 1, value.as_ref(), thrown);
            }
            if let Some(f) = self.frames.pop_box() {
                with(&g, |d| {
                    d.lent = false;
                    if d.state != GenState::Finished {
                        d.frame = Some(f);
                    }
                });
            }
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
        self.gen_ensure_initialized(g)?;
        self.gen_resume(g)
    }

    /// `Generator::send()`.
    pub(crate) fn gen_send(&mut self, g: &Obj, v: Value) -> VmResult<Value> {
        self.gen_ensure_initialized(g)?;
        if finished(g) {
            return Ok(Value::Null);
        }
        let root = self.gen_get_current(g)?;
        with(&root, |d| {
            if d.state != GenState::Running {
                if let (Some(t), Some(f)) = (d.send_target, d.frame.as_mut()) {
                    f.slots.tmps_mut()[t as usize] = v;
                } else if let (Some(t), Some(zf)) = (d.send_target, d.zf.as_ref()) {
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
        let root = self.gen_get_current(g)?;
        if finished(g) {
            return Ok(Value::Null);
        }
        Ok(with(&root, |d| d.value.clone())
            .flatten()
            .unwrap_or_default()
            .deref())
    }

    /// One `foreach` step over a generator: `next()` when `advance`, then
    /// the current key and value (as [`Vm::gen_current`]), or `None` once
    /// it is no longer valid (as [`Vm::gen_valid`]).
    pub(crate) fn gen_fetch(&mut self, g: &Obj, advance: bool) -> VmResult<Option<(Value, Value)>> {
        if advance {
            self.gen_next(g)?;
        }
        // Without a delegation parent and with a current value (or
        // finished), `gen_valid` and `gen_current` neither initialise nor
        // switch to another generator: read the state directly.
        let fast = with(g, |d| {
            if d.parent.is_some() || (d.value.is_none() && d.state != GenState::Finished) {
                return None;
            }
            Some(if d.state == GenState::Finished {
                None
            } else {
                Some((
                    d.key.clone().unwrap_or_default().deref(),
                    d.value.clone().unwrap_or_default(),
                ))
            })
        });
        if let Some(Some(r)) = fast {
            return Ok(r);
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
        if let Some(Some(v)) = with(g, |d| {
            (d.parent.is_none() && (d.value.is_some() || d.state == GenState::Finished))
                .then_some(d.state != GenState::Finished)
        }) {
            return Ok(v);
        }
        self.gen_ensure_initialized(g)?;
        self.gen_get_current(g)?;
        Ok(!finished(g))
    }

    /// Current key and value (the value keeps a yielded reference).
    pub(crate) fn gen_current(&mut self, g: &Obj) -> VmResult<(Value, Value)> {
        // As in `gen_valid`.
        if let Some(Some(r)) = with(g, |d| {
            (d.parent.is_none() && d.state != GenState::Finished && d.value.is_some()).then(|| {
                (
                    d.key.clone().unwrap_or_default().deref(),
                    d.value.clone().unwrap_or_default(),
                )
            })
        }) {
            return Ok(r);
        }
        self.gen_ensure_initialized(g)?;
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
        with(&root, |d| d.pending_exc = Some(e));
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
        if with(g, |d| d.state == GenState::Running || d.lent).unwrap_or(false) {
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
        if let Some(p) = with(g, |d| d.parent.take()).flatten() {
            remove_child(&p, g);
            bump_epoch();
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
            let r = if enter { self.gen_run(g) } else { Ok(()) };
            close(g);
            self.free_closed_gen_frames();
            return r;
        }
        // `zend_generator_cleanup_unfinished_execution`
        // (`cleanup_unfinished_calls`): a `new` suspended during its
        // argument evaluation is never destructed (gh9750-008).
        with(g, |d| {
            if let Some(f) = &d.frame {
                crate::exec::ctor_failed_unfinished(f.calls());
            }
        });
        let in_finally_scope = false;
        if state(g) != GenState::Suspended || !in_finally_scope {
            close(g);
            self.free_closed_gen_frames();
            return Ok(());
        }
        let Some(ge) = crate::fiber::create_graceful_exit() else {
            close(g);
            self.free_closed_gen_frames();
            return Ok(());
        };
        let ge_marker = ge.clone();
        // zend_generator_cleanup_unfinished_execution: release pending
        // calls and loop variables before entering `finally`.
        let released = with(g, |d| {
            d.forced_close = true;
            d.pending_exc = Some(ge.clone());
            d.frame.as_mut().map(|f| {
                (
                    std::mem::take(f.calls_mut()),
                    f.iters_mut()
                        .iter_mut()
                        .map(Option::take)
                        .collect::<Vec<_>>(),
                )
            })
        })
        .flatten();
        drop(released);
        self.run_pending_destructors()?;
        CLOSE_MARKERS.with(|m| m.borrow_mut().push(ge_marker));
        let r = self.gen_run(g);
        CLOSE_MARKERS.with(|m| m.borrow_mut().pop());
        close(g);
        self.free_closed_gen_frames();
        match r {
            Err(Throw::Exception(e)) if is_graceful(&e) => Ok(()),
            Err(Throw::Exception(e)) => {
                strip_graceful_previous(&e);
                Err(Throw::Exception(e))
            }
            other => other,
        }
    }
}

fn gen_obj(a: &Args) -> Obj {
    a.this_obj()
}

/// The generator a method was called on, borrowed: no handle of its own
/// on the native stack (a generator resumed from a fiber that suspends
/// inside it would otherwise hold one the collector cannot see).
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
fn g_debug_info(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let g = gen_obj(a);
    let name = with(&g, |d| d.func_name.clone()).unwrap_or_else(|| ZStr::from(""));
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
