// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Fibers (`Zend/zend_fibers.c`).
//!
//! Each fiber runs on its own native stack ([`stack::Coroutine`]), so a
//! fiber can suspend from anywhere: nested user calls, internal callbacks
//! (`array_map`), generators, destructors, `__get`, ...
//!
//! The VM frame stack (`vm.frames`) is shared. While a fiber runs, its
//! frames sit on top of the resumer's frames starting at a fixed index
//! `base` (indices held by the interpreter loops on the fiber's native stack
//! must stay valid across suspensions). When the resumer's stack is
//! shallower than `base`, invisible filler frames pad it; when it is deeper,
//! the frames just above `{main}` are set aside for the duration of the run
//! (they only matter for backtraces). On suspension the fiber's frames are
//! moved into the fiber object and the resumer's frames are restored.
//!
//! Destroying a suspended fiber (`zend_fiber_object_destroy`) resumes it
//! with an uncatchable "graceful exit" exception that runs `finally` blocks
//! and destructors while unwinding.

mod stack;

use crate::builtins::classbuilder::ClassBuilder;
use crate::class::{cflags, Class};
use crate::func::{flags, Args};
use crate::object;
use crate::observer::FiberContext;
use crate::vm::{Frame, FrameKind, PendingCall, Throw, Vm, VmResult};
use php_runtime::Owned;
use php_runtime::{Obj, Value, ZStr};
use stack::{Coroutine, StackError, Suspender};
use std::cell::RefCell;
use std::rc::Rc;

/// Fiber status (`ZEND_FIBER_STATUS_*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FiberState {
    /// Constructed, not started.
    Init,
    /// Running, or resuming another fiber (`caller != NULL`).
    Running,
    /// Suspended by `Fiber::suspend()`.
    Suspended,
    /// Returned, threw or bailed out.
    Dead,
}

/// The class a fiber object implements.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FiberKind {
    /// `Fiber`: `Fiber::suspend()` suspends the innermost one
    /// (`EG(active_fiber)`).
    Fiber,
    /// `zend_test`'s `_ZendTestFiber` (`ext/zend_test/fiber.c`), a symmetric
    /// coroutine with its own active-fiber pointer (`ZT_G(active_fiber)`):
    /// suspending either kind from inside the other suspends the contexts
    /// running above it together with it.
    Test,
}

/// Internal state of a `Fiber`.
#[derive(Debug)]
pub struct FiberData {
    /// `Fiber` or `_ZendTestFiber`.
    kind: FiberKind,
    /// The callable resolved by the constructor (`fci`/`fcc`: keeps the
    /// object a `[A::class, 'm']` callable bound to); taken by `start()`.
    call: Option<PendingCall>,
    /// What `start()` took, kept for the fiber's lifetime: php-src holds
    /// the `fci_cache` (its object, its closure) until the fiber is freed
    /// (`zend_fiber_object_free`).
    held: Option<PendingCall>,
    /// The callable as given to the constructor (`ReflectionFiber::getCallable`).
    pub callable: Value,
    /// Status.
    pub state: FiberState,
    /// `ZEND_FIBER_FLAG_THREW`.
    pub threw: bool,
    /// `ZEND_FIBER_FLAG_BAILOUT`.
    pub bailout: bool,
    /// `ZEND_FIBER_FLAG_DESTROYED`.
    pub destroyed: bool,
    /// The native stack (from `start()` until the fiber terminates).
    co: Option<Rc<Coroutine>>,
    /// Its number, for what libraries keep of the calls under way on it
    /// ([`php_runtime::fiber_local`]).
    stack: u64,
    /// Switches back to the resumer (valid while `co` lives).
    suspender: Option<Suspender>,
    /// The fiber's frames while it is suspended, in their boxes
    /// (`FrameStack`): a switch moves pointers.
    #[allow(clippy::vec_box)] // as `FrameStack`'s own
    pub frames: Vec<Box<Frame>>,
    /// Index of the fiber's first frame in `vm.frames`.
    pub base: usize,
    /// `vm.depth` of the fiber's native stack while suspended.
    depth: u32,
    /// `EG(error_reporting)` of the fiber while suspended (part of the VM
    /// state swapped by `zend_fiber_switch_context`).
    error_reporting: i64,
    /// Value (or error) passed by the last switch in either direction.
    transfer: Option<VmResult<Value>>,
    /// Return value.
    pub ret: Value,
    /// Fibers that were running above this one when it was suspended from
    /// inside them (a `Fiber::suspend()` inside a `_ZendTestFiber`, or the
    /// reverse), innermost last; resumed together with it.
    nested: Vec<Obj>,
    /// `_ZendTestFiber::pipeTo()`: started with this fiber's return value
    /// when it returns.
    target: Option<Obj>,
    /// Whether this is the target of another fiber's `pipeTo()`
    /// (`fiber->previous != NULL` before `start()`).
    is_target: bool,
    /// High-water native stack address of this fiber's coroutine stack,
    /// preserved across yields/resumes for `zend_call_stack_overflowed()`.
    native_stack_base: usize,
    /// The fiber's VM stack (`zend_fiber`'s `vm_stack`, made with
    /// `ZEND_FIBER_VM_STACK_SIZE` pages by `zend_fiber_execute`): its
    /// frames' blocks, which stay there while it is suspended. Made at
    /// the first switch into the fiber, freed when it terminates.
    vm_stack: Option<Box<crate::vm_stack::VmStack>>,
    /// The C-ops state of the suspended fiber (`EG(current_execute_data)`,
    /// the bridges into the old ops, where its old frames began, the main
    /// script's variables handed out), installed again when it resumes.
    zend: Option<ZendState>,
    /// `fiber->stack_bottom`: the frame of `zend_fiber_function` (an
    /// internal function without a name, which backtraces skip) the
    /// fiber's frames start from, linked to its resumer's frame while it
    /// runs.
    bottom: Option<Box<crate::vm_stack::ExecuteData>>,
}

/// [`FiberData::zend`].
#[derive(Debug)]
struct ZendState {
    /// [`Vm::gc_aliases`] of the suspended fiber's native code.
    aliases: Vec<usize>,
    /// [`Vm::attribute_call_sites`] of the attributes the fiber is making.
    attribute_sites: Vec<crate::vm::AttributeSite>,
    /// [`Vm::icall_mirror`] of the call whose argument was being converted
    /// when the fiber suspended.
    icall_mirror: crate::vm::IcallMirror,
    current_execute_data: *mut crate::vm_stack::ExecuteData,
    bridges: Vec<(usize, *mut crate::vm_stack::ExecuteData)>,
    old_base: usize,
    /// [`Vm::zend_bare_icall`]: the builtin the fiber suspended inside of
    /// (from a callback it made), running without a frame. It is part of
    /// the context as the internal function's frame is in C
    /// (`EG(current_execute_data)`): the fiber's while it runs, its
    /// resumer's otherwise.
    bare_icall: crate::vm::BareIcall,
    /// [`Vm::include_setup`] and [`Vm::including`]: the include the fiber
    /// suspended in the setup of (from an error handler or a stream wrapper
    /// it called), its resumer's while the fiber doesn't run.
    include_setup: crate::include::IncludeSetup,
    including: Option<(usize, &'static str, ZStr)>,
}

/// Runs `run` with a suspended fiber's frames current, as
/// `ReflectionFiber::getTrace()` does (`EG(current_execute_data) =
/// fiber->execute_data`): its old frames, and its C-ops state (the frame it
/// suspended in, the bridges into its old frames, rebased to them).
pub(crate) fn with_suspended_frames<R>(vm: &mut Vm, f: &Obj, run: impl FnOnce(&mut Vm) -> R) -> R {
    let (frames, zend, base, bottom) = with(f, |d| {
        let bottom = d
            .bottom
            .as_mut()
            .map_or(std::ptr::null_mut(), |b| std::ptr::from_mut(&mut **b));
        (std::mem::take(&mut d.frames), d.zend.take(), d.base, bottom)
    })
    .unwrap_or((Vec::new(), None, 0, std::ptr::null_mut()));
    let outer_frames = std::mem::replace(&mut vm.frames, frames.into());
    let (ced, bridges, old_base, icall) = match &zend {
        // No frame of the fiber's on C's ops (its bottom frame current):
        // the walk is its old frames'.
        Some(z) if z.current_execute_data == bottom => (
            std::ptr::null_mut(),
            z.bridges
                .iter()
                .map(|&(i, ex)| (i.saturating_sub(base), ex))
                .collect(),
            0,
            rebased_bare_icall(z.bare_icall, base),
        ),
        Some(z) => (
            z.current_execute_data,
            z.bridges
                .iter()
                .map(|&(i, ex)| (i.saturating_sub(base), ex))
                .collect(),
            z.old_base.saturating_sub(base),
            rebased_bare_icall(z.bare_icall, base),
        ),
        None => (
            std::ptr::null_mut(),
            Vec::new(),
            0,
            crate::vm::BareIcall::NONE,
        ),
    };
    let outer_ced = std::mem::replace(&mut vm.current_execute_data, ced);
    let outer_bridges = std::mem::replace(&mut vm.zend_bridges, bridges);
    let outer_old_base = std::mem::replace(&mut vm.zend_old_base, old_base);
    let outer_icall = std::mem::replace(&mut vm.zend_bare_icall, icall);
    let r = run(vm);
    vm.zend_bare_icall = outer_icall;
    vm.zend_old_base = outer_old_base;
    vm.zend_bridges = outer_bridges;
    vm.current_execute_data = outer_ced;
    let frames = std::mem::replace(&mut vm.frames, outer_frames);
    with(f, |d| {
        d.frames = frames.into_vec();
        d.zend = zend;
    });
    r
}

/// A suspended fiber's [`ZendState::bare_icall`] with its old frames
/// counted from `base` (where they start while it runs) as from 0.
fn rebased_bare_icall(icall: crate::vm::BareIcall, base: usize) -> crate::vm::BareIcall {
    match icall.depth.checked_sub(base) {
        Some(depth) if !icall.func.is_null() => crate::vm::BareIcall { depth, ..icall },
        _ => crate::vm::BareIcall::NONE,
    }
}

/// `ReflectionFiber::getTrace()` of a running fiber `f` whose old frames
/// are `vm.frames[base..end]` (`end` where the fiber it resumed, `inner`,
/// starts): `fiber->stack_bottom->prev_execute_data = NULL` and, when `f`
/// is not the active fiber, `EG(current_execute_data) =
/// fiber->execute_data` (the frame it resumed `inner` from, which
/// `inner`'s bottom frame links to).
pub(crate) fn with_running_frames<R>(
    vm: &mut Vm,
    f: &Obj,
    inner: Option<&Obj>,
    base: usize,
    end: usize,
    run: impl FnOnce(&mut Vm) -> R,
) -> R {
    let bottom_of = |o: &Obj| {
        with(o, |d| {
            d.bottom
                .as_mut()
                .map_or(std::ptr::null_mut(), |b| std::ptr::from_mut(&mut **b))
        })
        .unwrap_or(std::ptr::null_mut())
    };
    let bottom = bottom_of(f);
    let inner_bottom = inner.map_or(std::ptr::null_mut(), bottom_of);
    let ced = if inner_bottom.is_null() {
        vm.current_execute_data
    } else {
        // SAFETY: a running fiber's bottom frame (and the one of the fiber
        // it resumed) live in its `FiberData` while it runs.
        unsafe { (*inner_bottom).prev_execute_data }
    };
    let saved_prev = if bottom.is_null() {
        std::ptr::null_mut()
    } else {
        // SAFETY: as above.
        unsafe { std::mem::replace(&mut (*bottom).prev_execute_data, std::ptr::null_mut()) }
    };
    let bridges: Vec<_> = vm
        .zend_bridges
        .iter()
        .filter(|&&(i, _)| i >= base && i < end)
        .map(|&(i, ex)| (i - base, ex))
        .collect();
    let old_base = if inner_bottom.is_null() {
        vm.zend_old_base.saturating_sub(base)
    } else {
        vm.zend_old_base.min(end).saturating_sub(base)
    };
    let above = vm.frames.split_off_keeping_blocks(end.min(vm.frames.len()));
    let head: Vec<Box<crate::vm::Frame>> = vm.frames.drain(..base.min(vm.frames.len())).collect();
    let outer_ced = std::mem::replace(&mut vm.current_execute_data, ced);
    let outer_bridges = std::mem::replace(&mut vm.zend_bridges, bridges);
    let outer_old_base = std::mem::replace(&mut vm.zend_old_base, old_base);
    let r = run(vm);
    vm.zend_old_base = outer_old_base;
    vm.zend_bridges = outer_bridges;
    vm.current_execute_data = outer_ced;
    let mid = std::mem::take(&mut vm.frames);
    vm.frames = head.into();
    vm.frames.extend(mid);
    vm.frames.extend(above);
    if !bottom.is_null() {
        // SAFETY: as above.
        unsafe { (*bottom).prev_execute_data = saved_prev };
    }
    r
}

impl Drop for FiberData {
    /// The frames of a fiber that never finished go top-down (each block
    /// its stack's top as it goes), before the stack they are on.
    fn drop(&mut self) {
        while let Some(f) = self.frames.pop() {
            drop(f);
        }
    }
}

impl FiberData {
    /// The suspended fiber's frames on C's ops (`fiber->execute_data`
    /// down to `fiber->stack_bottom`), for `zend_fiber_object_gc`.
    pub(crate) fn zend_frames(
        &self,
    ) -> Option<(
        *mut crate::vm_stack::ExecuteData,
        *const crate::vm_stack::ExecuteData,
    )> {
        let z = self.zend.as_ref()?;
        let bottom = self
            .bottom
            .as_deref()
            .map_or(std::ptr::null(), std::ptr::from_ref);
        Some((z.current_execute_data, bottom))
    }

    fn new(call: PendingCall, callable: Value, kind: FiberKind) -> Self {
        FiberData {
            kind,
            call: Some(call),
            held: None,
            callable,
            state: FiberState::Init,
            threw: false,
            bailout: false,
            destroyed: false,
            co: None,
            stack: 0,
            suspender: None,
            frames: Vec::new(),
            base: 0,
            depth: 0,
            error_reporting: 0,
            transfer: None,
            ret: Value::Null,
            nested: Vec::new(),
            target: None,
            is_target: false,
            native_stack_base: 0,
            vm_stack: None,
            zend: None,
            bottom: None,
        }
    }
}

fn with<R>(o: &Obj, f: impl FnOnce(&mut FiberData) -> R) -> Option<R> {
    object::internal::<FiberData, R>(o, f)
}

/// Extra room left below a fiber's frames so that it can later be resumed
/// from a deeper call stack without hiding frames from backtraces.
const SLACK: usize = 32;

/// `ZEND_FIBER_DEFAULT_C_STACK_SIZE`.
const DEFAULT_STACK: usize = 4096 * 512;

/// Our interpreter needs more native stack per PHP-level nesting than
/// php-src does; scale `fiber.stack_size` by this factor.
pub(crate) const STACK_SCALE: usize = 4;

/// Conservative native stack use of one nested interpreter loop, used to
/// turn the stack size into a nesting budget (`vm.depth`) so that deep
/// recursion fails with an error instead of hitting the guard page.
const BYTES_PER_LEVEL: usize = 64 * 1024;

/// Default `error_reporting` (`E_ALL`).
const E_ALL: i64 = 30719;

/// Nesting limit enforced by `Vm::execute`.
const MAX_DEPTH: u32 = 20000;

thread_local! {
    static GRACEFUL_EXIT: RefCell<Option<Rc<Class>>> = const { RefCell::new(None) };
}

/// Whether `o` is the internal "graceful exit" unwinding object
/// (`zend_is_graceful_exit`), which no `catch` block matches.
pub(crate) fn is_graceful_exit(o: &Obj) -> bool {
    GRACEFUL_EXIT.with(|g| {
        g.borrow()
            .as_ref()
            .is_some_and(|c| Rc::ptr_eq(c, object::class_of(o)))
    })
}

/// `builtin_name` of the code-less frame standing for a fiber's bottom
/// frame (`zend_fiber_function`) when it is started by the engine itself
/// rather than by `Fiber->start()` (`zend_fiber_start` from the collector):
/// it attributes the fiber's first call to "[internal function]" and shows
/// no entry of its own.
const BOTTOM_FRAME: &str = "{fiber}";

/// `builtin_name` of the bottom frame of a suspended fiber resumed by its
/// destruction: `Fiber::suspend()` clears `stack_bottom->prev_execute_data`
/// and `zend_fiber_object_destroy` does not set it again, so backtraces
/// taken while the fiber unwinds end there (see [`ends_backtrace`]).
const DETACHED_FRAME: &str = "{detached fiber}";

/// Whether backtraces stop at `f` (the bottom of a fiber whose
/// `prev_execute_data` is `NULL`).
pub(crate) fn ends_backtrace(f: &Frame) -> bool {
    f.kind() == FrameKind::Builtin
        && f.func_ref().is_none()
        && (*f.builtin_name_ref())
            .as_ref()
            .is_some_and(|n| n.as_bytes() == DETACHED_FRAME.as_bytes())
}

/// Whether `f` is the call a fiber's frames link to on C's ops already:
/// `Fiber->start()`/`resume()`/`throw()`, or the collector's
/// `gc_destructor_fiber()`.
pub(crate) fn links_fiber(f: &Frame) -> bool {
    let Some(func) = f.func_ref() else {
        return false;
    };
    let name = func.name();
    match f.scope() {
        Some(c) => {
            c.lc_name.as_bytes() == b"fiber"
                && matches!(name.as_bytes(), b"start" | b"resume" | b"throw")
        }
        None => name.as_bytes() == b"gc_destructor_fiber",
    }
}

pub(crate) fn create_graceful_exit() -> Option<Obj> {
    let cls = GRACEFUL_EXIT.with(|g| g.borrow().clone())?;
    Some(object::new_object(cls, Vec::new()))
}

/// How the resumer's frames were adjusted to put the fiber's frames at
/// their base index.
enum Prefix {
    /// Nothing to do.
    Exact,
    /// `n` filler frames were inserted at `pos`.
    Fillers { pos: usize, n: usize },
    /// These frames were removed from index 1.
    #[allow(clippy::vec_box)] // as `FrameStack`'s own
    Stash(Vec<Box<Frame>>),
}

/// The observer view of `fiber`'s context, with `caller` as `fiber->caller`.
fn context_of(fiber: &Obj, caller: Option<usize>) -> FiberContext {
    let (status, destroyed, threw, kind) = with(fiber, |d| (d.state, d.destroyed, d.threw, d.kind))
        .unwrap_or((FiberState::Init, false, false, FiberKind::Fiber));
    FiberContext {
        id: fiber.addr(),
        is_fiber: kind == FiberKind::Fiber,
        status,
        destroyed,
        threw,
        caller,
    }
}

impl Vm {
    /// Identity of the context running with `depth` fibers active: the
    /// main context (`EG(main_fiber_context)`) for 0.
    fn fiber_context_id(&self, depth: usize) -> usize {
        depth
            .checked_sub(1)
            .and_then(|i| self.fibers.get(i))
            .map_or(std::ptr::from_ref(self) as usize, Obj::addr)
    }

    /// The observer view of the context running with `depth` fibers active
    /// (a running fiber's caller is the context that resumed it).
    fn fiber_stack_context(&self, depth: usize) -> FiberContext {
        match depth.checked_sub(1).and_then(|i| self.fibers.get(i)) {
            Some(f) => context_of(f, Some(self.fiber_context_id(depth - 1))),
            None => FiberContext {
                id: self.fiber_context_id(0),
                is_fiber: false,
                status: FiberState::Running,
                destroyed: false,
                threw: false,
                caller: None,
            },
        }
    }

    /// Indices in `vm.frames` of the first frame of each running fiber,
    /// outermost first (where php-src's fiber stacks start with their
    /// `{main}`-like bottom frame, `zend_fiber_execute`).
    #[must_use]
    pub fn running_fiber_bases(&self) -> Vec<usize> {
        self.fibers
            .iter()
            .filter_map(|f| with(f, |d| d.base))
            .collect()
    }

    #[cold]
    fn fiber_error(&mut self, msg: &str) -> Throw {
        self.make_throw("FiberError", msg)
    }

    /// A frame that backtraces skip but whose location is that of `model`.
    fn filler_frame(&self, model: &Frame) -> Frame {
        let kind = if model.kind() == FrameKind::Builtin {
            FrameKind::Builtin
        } else {
            FrameKind::ConstExpr
        };
        let mut f = Frame::new(self.empty_code.clone(), kind);
        f.set_code(crate::func::Handle::clone(model.code()));
        f.set_ip(model.ip());
        f
    }

    /// Makes `self.frames.len() == base`, keeping the topmost frame (the
    /// `Fiber->start()`/`resume()` call) on top.
    fn fiber_install_prefix(&mut self, base: usize) -> Prefix {
        let d = self.frames.len();
        if d == 0 || base < 2 {
            // Nothing to keep in place: pad (or leave as is).
            if d < base {
                let model = self.frames.last().map(|m| self.filler_frame(m));
                let n = base - d;
                for _ in 0..n {
                    let f = match &model {
                        Some(m) => self.filler_frame(m),
                        None => Frame::new(self.empty_code.clone(), FrameKind::ConstExpr),
                    };
                    self.frames.insert(d.saturating_sub(1), f);
                }
                return Prefix::Fillers {
                    pos: d.saturating_sub(1),
                    n,
                };
            }
            return Prefix::Exact;
        }
        match d.cmp(&base) {
            std::cmp::Ordering::Equal => Prefix::Exact,
            std::cmp::Ordering::Less => {
                let n = base - d;
                let pos = d - 1;
                let model_idx = d.saturating_sub(2);
                let fillers: Vec<Box<Frame>> = (0..n)
                    .map(|_| Box::new(self.filler_frame(&self.frames[model_idx])))
                    .collect();
                self.frames.splice(pos..pos, fillers);
                Prefix::Fillers { pos, n }
            }
            std::cmp::Ordering::Greater => {
                let n = d - base;
                Prefix::Stash(self.frames.drain(1..=n).collect())
            }
        }
    }

    fn fiber_restore_prefix(&mut self, p: Prefix) {
        match p {
            Prefix::Exact => {}
            Prefix::Fillers { pos, n } => {
                let end = (pos + n).min(self.frames.len());
                self.frames.drain(pos.min(end)..end);
            }
            Prefix::Stash(v) => {
                let at = 1.min(self.frames.len());
                self.frames.splice(at..at, v);
            }
        }
    }

    /// `zend_fiber_resume_internal`: switches into `fiber`, passing `input`
    /// (the value `Fiber::suspend()` returns, or the error it throws), and
    /// returns what the fiber passes back when it suspends or terminates.
    fn fiber_switch_in(&mut self, fiber: &Obj, input: VmResult<Value>) -> VmResult<Value> {
        if self.observer.enabled && with(fiber, |d| d.co.is_some()).unwrap_or(false) {
            // `zend_fiber_switch_context`: notified before the statuses change.
            let from = self.fiber_stack_context(self.fibers.len());
            let to = context_of(fiber, Some(from.id));
            self.observer_fiber_switch(&from, &to);
        }
        let Some((co, stack, base, frames, depth, er, nested, fiber_vm_stack)) = with(fiber, |d| {
            d.state = FiberState::Running;
            d.transfer = Some(input);
            let fiber_vm_stack: *mut crate::vm_stack::VmStack =
                &raw mut **d.vm_stack.get_or_insert_with(|| {
                    Box::new(crate::vm_stack::VmStack::with_page_size(
                        crate::vm_stack::FIBER_PAGE_SIZE,
                    ))
                });
            (
                d.co.clone(),
                d.stack,
                d.base,
                std::mem::take(&mut d.frames),
                d.depth,
                d.error_reporting,
                std::mem::take(&mut d.nested),
                fiber_vm_stack,
            )
        }) else {
            return Ok(Value::Null);
        };
        let Some(co) = co else {
            return Ok(Value::Null);
        };
        let prefix = self.fiber_install_prefix(base);
        // `EG(vm_stack)` is the fiber's while it runs
        // (`zend_fiber_switch_context` swaps it); its frames' blocks are
        // there already.
        let resumer_vm_stack = crate::vm_stack::set_current(fiber_vm_stack);
        // `EG(vm_stack)` switched with the context (`zend_fiber_switch_context`).
        let resumer_eg_stack = std::mem::replace(&mut self.vm_stack, fiber_vm_stack);
        self.frames.extend(frames);
        let saved_depth = std::mem::replace(&mut self.depth, depth);
        let saved_er = std::mem::replace(&mut self.error_reporting, er);
        let active = self.fibers.len();
        self.fibers.push(fiber.clone());
        self.fibers.extend(nested);
        // The fiber runs on its own native stack: preserve its high-water
        // stack base across yields and resumes for `zend_call_stack_overflowed`.
        let fiber_stack = match self.ini.typed("fiber.stack_size") {
            php_support::ini::IniTyped::Long(n) => usize::try_from(n).unwrap_or(DEFAULT_STACK),
            _ => DEFAULT_STACK,
        }
        .saturating_mul(STACK_SCALE)
        .max(1 << 20);
        let fiber_base = with(fiber, |d| d.native_stack_base).unwrap_or(0);
        let saved_stack = (
            std::mem::replace(&mut self.native_stack_base, fiber_base),
            std::mem::replace(&mut self.native_stack_size, fiber_stack),
        );
        // The C-ops state: the resumer's set aside, the fiber's (when it
        // ran before) installed.
        let resumer_ced = self.current_execute_data;
        let resumer_bridges = self.zend_bridges.len();
        let resumer_aliases = self.gc_aliases.len();
        let resumer_sites = self.attribute_call_sites.len();
        let resumer_mirror = std::mem::replace(
            &mut self.icall_mirror,
            (std::ptr::null_mut(), 0, std::ptr::null()),
        );
        let resumer_old_base = self.zend_old_base;
        // `fiber->stack_bottom->prev_execute_data = EG(current_execute_data)`:
        // the fiber's frames start from its bottom frame, linked to this
        // resumer's.
        let bottom = with(fiber, |d| {
            let b = d.bottom.get_or_insert_with(|| {
                Box::new(crate::vm_stack::ExecuteData {
                    opline: std::ptr::null(),
                    call: std::ptr::null_mut(),
                    return_value: std::ptr::null_mut(),
                    func: std::ptr::null(),
                    this: crate::vm_stack::RawZval {
                        word: 0,
                        type_info: 0,
                        num_args: 0,
                    },
                    prev_execute_data: std::ptr::null_mut(),
                    symbol_table: std::ptr::null_mut(),
                    run_time_cache: std::ptr::null_mut(),
                    extra_named_params: std::ptr::null_mut(),
                })
            });
            // Not when resumed by its destruction (`zend_fiber_object_destroy`
            // leaves the link the suspension cleared), and never for a
            // `_ZendTestFiber` (`zend_test_fiber_execute` zeroes its bottom
            // frame: a backtrace ends inside the fiber).
            b.prev_execute_data = if d.destroyed || d.kind == FiberKind::Test {
                std::ptr::null_mut()
            } else {
                resumer_ced
            };
            std::ptr::from_mut::<crate::vm_stack::ExecuteData>(&mut **b)
        });
        if let Some(b) = bottom {
            // SAFETY: the fiber's own frame, boxed (its address stable).
            unsafe { (*b).func = crate::zend_execute::zend_fiber_function(self).cast() };
        }
        let mut fiber_icall = crate::vm::BareIcall::NONE;
        let mut fiber_setup = crate::include::IncludeSetup::default();
        let mut fiber_including = None;
        if let Some(z) = with(fiber, |d| d.zend.take()).flatten() {
            self.current_execute_data = z.current_execute_data;
            self.zend_bridges.extend(z.bridges);
            self.gc_aliases.extend(z.aliases);
            self.attribute_call_sites.extend(z.attribute_sites);
            self.icall_mirror = z.icall_mirror;
            self.zend_old_base = z.old_base;
            fiber_icall = z.bare_icall;
            fiber_setup = z.include_setup;
            fiber_including = z.including;
        } else if let Some(b) = bottom {
            // `zend_fiber_execute`: `EG(current_execute_data)` the bottom
            // frame.
            self.current_execute_data = b;
        }
        // The builtin running bare: the fiber's (none at its start), the
        // resumer's (`Fiber::resume()`, or a builtin whose callback
        // resumes) set aside.
        let resumer_icall = std::mem::replace(&mut self.zend_bare_icall, fiber_icall);
        // The include being set up, likewise.
        let resumer_setup = std::mem::replace(&mut self.include_setup, fiber_setup);
        let resumer_including = std::mem::replace(&mut self.including, fiber_including);
        let resumer_stack = php_runtime::fiber_local::set_current(stack);
        let finished = co.resume();
        php_runtime::fiber_local::set_current(resumer_stack);
        // Suspended or finished: `stack_bottom->prev_execute_data = NULL`.
        if let Some(b) = bottom {
            // SAFETY: as above.
            unsafe { (*b).prev_execute_data = std::ptr::null_mut() };
        }
        let fiber_zend = ZendState {
            current_execute_data: std::mem::replace(&mut self.current_execute_data, resumer_ced),
            bridges: self
                .zend_bridges
                .split_off(resumer_bridges.min(self.zend_bridges.len())),
            aliases: self
                .gc_aliases
                .split_off(resumer_aliases.min(self.gc_aliases.len())),
            attribute_sites: self
                .attribute_call_sites
                .split_off(resumer_sites.min(self.attribute_call_sites.len())),
            icall_mirror: std::mem::replace(&mut self.icall_mirror, resumer_mirror),
            old_base: std::mem::replace(&mut self.zend_old_base, resumer_old_base),
            bare_icall: std::mem::replace(&mut self.zend_bare_icall, resumer_icall),
            include_setup: std::mem::replace(&mut self.include_setup, resumer_setup),
            including: std::mem::replace(&mut self.including, resumer_including),
        };
        if !finished {
            with(fiber, |d| d.zend = Some(fiber_zend));
        }
        let updated_base = std::mem::replace(&mut self.native_stack_base, saved_stack.0);
        with(fiber, |d| d.native_stack_base = updated_base);
        self.native_stack_size = saved_stack.1;
        // `fiber` and, when it was suspended from inside fibers it started
        // (of the other kind), those fibers.
        let mut nested = self.fibers.split_off(active.min(self.fibers.len()));
        let nested = if nested.is_empty() {
            nested
        } else {
            nested.split_off(1)
        };
        let fiber_depth = std::mem::replace(&mut self.depth, saved_depth);
        let fiber_er = std::mem::replace(&mut self.error_reporting, saved_er);
        let frames = if self.frames.len() > base {
            self.frames.split_off_keeping_blocks(base)
        } else {
            Vec::new()
        };
        crate::vm_stack::set_current(resumer_vm_stack);
        self.vm_stack = resumer_eg_stack;
        self.fiber_restore_prefix(prefix);
        let out = with(fiber, |d| {
            if finished {
                d.state = FiberState::Dead;
                d.co = None;
                d.suspender = None;
                debug_assert!(frames.is_empty());
                d.vm_stack = None;
            } else {
                d.frames = frames;
                d.depth = fiber_depth;
                d.error_reporting = fiber_er;
                d.nested = nested;
            }
            d.transfer.take()
        })
        .flatten();
        drop(co);
        if finished && self.observer.enabled {
            // `zend_fiber_destroy_context`, after switching back.
            self.observer_fiber_lifecycle(&context_of(fiber, None), true);
        }
        out.unwrap_or(Ok(Value::Null))
    }

    /// A code-less internal frame named `name` (no backtrace entry).
    fn hidden_frame(&self, name: &str) -> Frame {
        let mut f = Frame::new(self.empty_code.clone(), FrameKind::Builtin);
        *f.builtin_name_mut() = Some(ZStr::from(name));
        f
    }

    /// `zend_fiber_start` called by the engine (the collector's destructor
    /// fiber, `gc_create_destructor_fiber`): starts `fiber` without a
    /// `Fiber->start()` frame. The fiber's bottom frame links to the
    /// current frame, so its backtraces continue with the caller (e.g.
    /// `gc_collect_cycles()`). Returns what the fiber passes back when it
    /// suspends or terminates.
    pub(crate) fn fiber_start_internal(&mut self, fiber: &Obj) -> VmResult<Value> {
        if state_of(fiber) != FiberState::Init {
            return Err(self.fiber_error("Cannot start a fiber that has already been started"));
        }
        let bottom = self.hidden_frame(BOTTOM_FRAME);
        self.frames.push(bottom);
        let depth = self.frames.len();
        let r = self
            .fiber_create_context(fiber, Vec::new(), Vec::new())
            .and_then(|()| self.fiber_switch_in(fiber, Ok(Value::Null)));
        self.frames.truncate(depth - 1);
        r
    }

    /// `zend_fiber_resume` called by the engine, as [`Self::fiber_start_internal`]
    /// is: resumes `fiber`, which is suspended.
    pub(crate) fn fiber_resume_internal(&mut self, fiber: &Obj) -> VmResult<Value> {
        let bottom = self.hidden_frame(BOTTOM_FRAME);
        self.frames.push(bottom);
        let depth = self.frames.len();
        let r = self.fiber_switch_in(fiber, Ok(Value::Null));
        self.frames.truncate(depth - 1);
        r
    }

    /// `zend_fiber_suspend` called by the engine: suspends the running fiber,
    /// whose own function calls it.
    ///
    /// # Errors
    /// The graceful exit when the fiber is destroyed, or what
    /// `Fiber->throw()` threw into it.
    pub(crate) fn fiber_suspend_internal(&mut self) -> VmResult<()> {
        match innermost(self, FiberKind::Fiber) {
            Some(i) => switch_out(self, i, Value::Null, FiberKind::Fiber).map(|_| ()),
            None => Err(self.fiber_error("Cannot suspend outside of a fiber")),
        }
    }

    /// Creates the native stack of a fiber about to start.
    fn fiber_create_context(
        &mut self,
        fiber: &Obj,
        args: Vec<Value>,
        named: Vec<(ZStr, Value)>,
    ) -> VmResult<()> {
        let requested = match self.ini.typed("fiber.stack_size") {
            php_support::ini::IniTyped::Long(n) => usize::try_from(n).unwrap_or(0),
            _ => DEFAULT_STACK,
        };
        if requested < stack::MIN_STACK {
            return Err(self.make_throw(
                "Exception",
                &format!(
                    "Fiber stack size is too small, it needs to be at least {} bytes",
                    stack::MIN_STACK
                ),
            ));
        }
        let size = requested.saturating_mul(STACK_SCALE).max(1 << 20);
        let Some(mut call) = with(fiber, |d| {
            let call = d.call.take();
            d.held.clone_from(&call);
            call
        })
        .flatten() else {
            return Err(self.fiber_error("Cannot start a fiber that has already been started"));
        };
        call.args = args.into_iter().collect();
        self.bind_named_args(&mut call, named)?;
        let vm_ptr: *mut Vm = self;
        let body = Box::new(move |s: &Suspender| {
            // SAFETY: the body only runs inside `Coroutine::resume`, called
            // by `fiber_switch_in` while it holds `&mut Vm` and does not use
            // it until `resume` returns: control is handed back and forth,
            // never shared. The VM does not move while scripts run.
            let vm = unsafe { &mut *vm_ptr };
            fiber_body(vm, *s, call);
        });
        match Coroutine::new(size, body) {
            Ok(co) => {
                let budget = u32::try_from(size / BYTES_PER_LEVEL)
                    .unwrap_or(MAX_DEPTH)
                    .min(MAX_DEPTH);
                let base = self.frames.len() + SLACK;
                // Fibers start with the INI error_reporting, not a value
                // lowered by a `@` around `start()`.
                let er = match self.ini.get("error_reporting") {
                    Some(v) if !v.is_empty() => std::str::from_utf8(v)
                        .ok()
                        .and_then(|s| s.trim().parse::<i64>().ok())
                        .unwrap_or(0),
                    _ => E_ALL,
                };
                with(fiber, |d| {
                    d.co = Some(Rc::new(co));
                    d.stack = php_runtime::fiber_local::new_stack();
                    d.base = base;
                    d.depth = MAX_DEPTH - budget;
                    d.error_reporting = er;
                });
                if php_runtime::hint::unexpected(self.observer.enabled) {
                    // `zend_fiber_init_context`.
                    self.observer_fiber_lifecycle(&context_of(fiber, None), false);
                }
                Ok(())
            }
            Err(StackError::TooSmall) => Err(self.make_throw(
                "Exception",
                &format!(
                    "Fiber stack size is too small, it needs to be at least {} bytes",
                    stack::MIN_STACK
                ),
            )),
            Err(StackError::Mmap(m)) => Err(self.make_throw(
                "Exception",
                &format!("Fiber stack allocate failed: mmap failed: {m}"),
            )),
            Err(StackError::Unsupported) => {
                Err(self.fiber_error("Fibers are not supported on this platform"))
            }
        }
    }
}

/// `zend_fiber_execute`: runs on the fiber's own stack.
fn fiber_body(vm: &mut Vm, s: Suspender, call: PendingCall) {
    // No strong reference to the fiber may live on its own stack, or an
    // unreferenced suspended fiber would never be destroyed.
    let Some(kind) = vm.fibers.last().and_then(|f| {
        with(f, |d| {
            d.suspender = Some(s);
            d.kind
        })
    }) else {
        return;
    };
    // `zend_test_fiber_execute` starts its VM stack with a zeroed frame
    // without `prev_execute_data`: backtraces end inside the fiber.
    let bottom = (kind == FiberKind::Test).then(|| {
        vm.frames
            .push(Frame::new(vm.empty_code.clone(), FrameKind::Main));
        vm.frames.len()
    });
    // `zend_fiber_execute`'s `zend_call_function` of an internal function
    // (the collector's destructor fiber): its frame on C's stack.
    let icall = match &call.func {
        crate::func::Func::Builtin(b)
            if !vm.current_execute_data.is_null() && call.scope.is_none() =>
        {
            // SAFETY: the fiber's bottom frame is current.
            Some(unsafe { crate::zend_execute::push_internal_call_frame(vm, b, &call.args) })
        }
        _ => None,
    };
    let r = vm.call_pending(call);
    // The function's frame was left and its variables released
    // (`zend_call_function`): the destructors that queued run now, on the
    // fiber, before it ends (a fiber it held is destroyed first); one's
    // throw is the call's. (With the exception that left the function
    // pending, the graceful exit of a fiber being destroyed too.)
    let r = match r {
        r if crate::object::has_pending_destructors() => vm.run_due_after(r),
        r => r,
    };
    if let Some(c) = icall {
        // SAFETY: pushed above; the frames its callees pushed are gone.
        unsafe { crate::zend_execute::pop_internal_call_frame(vm, c) };
    }
    if let Some(n) = bottom {
        vm.frames.truncate(n - 1);
    }
    let Some(fiber) = vm.fibers.last().cloned() else {
        return;
    };
    let destroyed = with(&fiber, |d| d.destroyed).unwrap_or(false);
    let out = match r {
        Ok(v) => {
            with(&fiber, |d| d.ret = v.deref());
            Ok(Value::Null)
        }
        Err(Throw::Exception(e)) if destroyed && is_graceful_exit(&e) => Ok(Value::Null),
        Err(Throw::Exception(e)) => {
            with(&fiber, |d| d.threw = true);
            Err(Throw::Exception(e))
        }
        Err(Throw::Fatal) => {
            with(&fiber, |d| d.bailout = true);
            Err(Throw::Fatal)
        }
        Err(e) => Err(e),
    };
    with(&fiber, |d| {
        d.transfer = Some(out);
        d.state = FiberState::Dead;
    });
    if php_runtime::hint::unexpected(vm.observer.enabled) {
        // The final switch back to the caller (`zend_fiber_trampoline`).
        let depth = vm.fibers.len();
        let from = context_of(&fiber, None);
        let to = vm.fiber_stack_context(depth - 1);
        vm.observer_fiber_switch(&from, &to);
    }
}

pub(crate) fn state_of(o: &Obj) -> FiberState {
    with(o, |d| d.state).unwrap_or(FiberState::Init)
}

fn fiber_construct(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let o = a.this_obj();
    let callable = a.at(0);
    // `Z_PARAM_FUNC` runs before the "twice" check.
    let call = resolve_fiber_callable(vm, a, &callable)?;
    if object::has_internal::<FiberData>(&o) {
        return Err(vm.fiber_error("Cannot call constructor twice"));
    }
    object::set_internal(&o, FiberData::new(call, callable, FiberKind::Fiber));
    Ok(Value::Null)
}

/// `Z_PARAM_FUNC(fiber->fci, fiber->fci_cache)`: `zend_fcall_info_init`
/// resolves the callable once, in the constructing user frame's scope,
/// raising its deprecations ("Use of \"parent\" in callables …",
/// `["C", "P::m"]` forms) there; the fiber calls that resolution from
/// wherever it is started (`zend_call_function` with the cache, a
/// `ZEND_CALL_DYNAMIC` call). The `callable` parameter type already
/// rejected what does not resolve, unless resolving it again failed.
fn resolve_fiber_callable(vm: &mut Vm, a: &Args, callable: &Value) -> VmResult<PendingCall> {
    match vm.resolve_callable(callable)? {
        Ok(mut call) => {
            call.dynamic = true;
            Ok(call)
        }
        Err(reason) => Err(a.type_error(vm, 1, &format!("must be a valid callback, {reason}"))),
    }
}

/// `zend_fiber_switch_blocked()` (ticks, signal handlers).
fn check_switch(vm: &mut Vm) -> VmResult<()> {
    if vm.fiber_switch_block > 0 {
        return Err(vm.fiber_error("Cannot switch fibers in current execution context"));
    }
    Ok(())
}

fn fiber_start(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    check_switch(vm)?;
    let o = a.this_obj();
    if state_of(&o) != FiberState::Init {
        return Err(vm.fiber_error("Cannot start a fiber that has already been started"));
    }
    let args: Vec<Value> = a.values.to_vec();
    let named = std::mem::take(&mut a.named);
    vm.fiber_create_context(&o, args, named)?;
    vm.fiber_switch_in(&o, Ok(Value::Null))
}

fn fiber_resume(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    check_switch(vm)?;
    let o = a.this_obj();
    if state_of(&o) != FiberState::Suspended {
        return Err(vm.fiber_error("Cannot resume a fiber that is not suspended"));
    }
    let v = a.get(0).unwrap_or(Value::Null);
    vm.fiber_switch_in(&o, Ok(v))
}

fn fiber_throw(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    check_switch(vm)?;
    let o = a.this_obj();
    let Owned::Object(e) = a.at(0).into_owned() else {
        return Ok(Value::Null);
    };
    if state_of(&o) != FiberState::Suspended {
        return Err(vm.fiber_error("Cannot resume a fiber that is not suspended"));
    }
    vm.fiber_switch_in(&o, Err(Throw::Exception(e)))
}

fn fiber_get_return(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let o = a.this_obj();
    let Some((state, threw, bailout, ret)) =
        with(&o, |d| (d.state, d.threw, d.bailout, d.ret.clone()))
    else {
        return Err(vm.fiber_error("Cannot get fiber return value: The fiber has not been started"));
    };
    let msg = match state {
        FiberState::Dead if threw => "The fiber threw an exception",
        FiberState::Dead if bailout => "The fiber exited with a fatal error",
        FiberState::Dead => return Ok(ret),
        FiberState::Init => "The fiber has not been started",
        _ => "The fiber has not returned",
    };
    Err(vm.fiber_error(&format!("Cannot get fiber return value: {msg}")))
}

#[allow(clippy::unnecessary_wraps)] // builtin signature
fn fiber_is_started(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    Ok(Value::Bool(state_of(&a.this_obj()) != FiberState::Init))
}
#[allow(clippy::unnecessary_wraps)] // builtin signature
fn fiber_is_suspended(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    Ok(Value::Bool(
        state_of(&a.this_obj()) == FiberState::Suspended,
    ))
}
#[allow(clippy::unnecessary_wraps)] // builtin signature
fn fiber_is_running(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    Ok(Value::Bool(state_of(&a.this_obj()) == FiberState::Running))
}
#[allow(clippy::unnecessary_wraps)] // builtin signature
fn fiber_is_terminated(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    Ok(Value::Bool(state_of(&a.this_obj()) == FiberState::Dead))
}

/// Index in `vm.fibers` of the innermost running fiber of `kind`
/// (`EG(active_fiber)` / `ZT_G(active_fiber)`).
fn innermost(vm: &Vm, kind: FiberKind) -> Option<usize> {
    vm.fibers
        .iter()
        .rposition(|f| with(f, |d| d.kind == kind).unwrap_or(false))
}

fn fiber_suspend(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let v = a.get(0).unwrap_or(Value::Null);
    suspend_innermost(vm, v, FiberKind::Fiber)
}

/// `Fiber::suspend()` / `_ZendTestFiber::suspend()`: suspends the innermost
/// fiber of `kind` together with any fibers of the other kind running
/// above it, which are resumed with it (`fiber->previous`).
fn suspend_innermost(vm: &mut Vm, v: Value, kind: FiberKind) -> VmResult<Value> {
    let Some(index) = innermost(vm, kind) else {
        return Err(vm.fiber_error("Cannot suspend outside of a fiber"));
    };
    if kind == FiberKind::Fiber && with(&vm.fibers[index], |d| d.destroyed).unwrap_or(false) {
        return Err(vm.fiber_error("Cannot suspend in a force-closed fiber"));
    }
    check_switch(vm)?;
    switch_out(vm, index, v, kind)
}

/// `zend_fiber_suspend_internal`: suspends the running fiber `index` of
/// `kind`, passing `v`; returns what it is resumed with.
fn switch_out(vm: &mut Vm, index: usize, v: Value, kind: FiberKind) -> VmResult<Value> {
    let fiber = vm.fibers[index].clone();
    if php_runtime::hint::unexpected(vm.observer.enabled) {
        // `zend_fiber_suspend_internal` clears `caller` before switching.
        let from = context_of(&fiber, None);
        let to = vm.fiber_stack_context(index);
        vm.observer_fiber_switch(&from, &to);
    }
    let Some(s) = with(&fiber, |d| {
        d.transfer = Some(Ok(v));
        d.state = FiberState::Suspended;
        d.suspender
    })
    .flatten() else {
        return Err(vm.fiber_error("Cannot switch fibers in current execution context"));
    };
    // Do not keep the fiber alive from its own stack while suspended.
    drop(fiber);
    s.suspend();
    // Resumed: the same fiber is again the innermost of its kind.
    innermost(vm, kind)
        .and_then(|i| with(&vm.fibers[i], |d| d.transfer.take()).flatten())
        .unwrap_or(Ok(Value::Null))
}

#[allow(clippy::unnecessary_wraps)] // builtin signature
fn fiber_get_current(vm: &mut Vm, _a: &mut Args) -> VmResult<Value> {
    Ok(
        innermost(vm, FiberKind::Fiber)
            .map_or(Value::Null, |i| Value::Object(vm.fibers[i].clone())),
    )
}

/// `zend_fiber_object_destroy` (the `dtor_obj` handler): unwinds a
/// suspended fiber.
fn fiber_destroy(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let o = a.this_obj();
    if state_of(&o) != FiberState::Suspended {
        return Ok(Value::Null);
    }
    let Some(g) = create_graceful_exit() else {
        return Ok(Value::Null);
    };
    with(&o, |d| d.destroyed = true);
    // php-src destroys from the `dtor_obj` handler, without a call frame:
    // replace our `__destruct` frame by an internal call-site boundary.
    // Its name stops caller lookup, but no function means no trace entry.
    // The fiber was suspended, which cleared its link to the resumer
    // (`stack_bottom->prev_execute_data = NULL`), and destruction resumes
    // it without setting a new one: its backtraces end at this frame.
    let own = vm.frames.pop();
    let hidden = vm.hidden_frame(DETACHED_FRAME);
    vm.frames.push(hidden);
    let r = vm.fiber_switch_in(&o, Err(Throw::Exception(g)));
    vm.frames.pop();
    if let Some(f) = own {
        vm.frames.push(f);
    }
    if let Err(Throw::Exception(e)) = &r {
        crate::generator::strip_graceful_previous(e);
    }
    r.map(|_| Value::Null)
}

fn fiber_error_construct(vm: &mut Vm, _a: &mut Args) -> VmResult<Value> {
    Err(vm.make_throw(
        "Error",
        "The \"FiberError\" class is reserved for internal use and cannot be manually instantiated",
    ))
}

/// Registers `Fiber` and `FiberError`.
/// `zend_fiber_object_gc`: everything a fiber owns — the resolved call of
/// a fiber not started yet, the callable, the frames of a suspended fiber,
/// the value in transit and the return value. (Rust temporaries on the
/// fiber's native stack stay invisible: treated as external references.)
fn gc_traverse(d: &FiberData, v: &mut crate::gc::GcVisitor<'_>) {
    for c in d.call.iter().chain(&d.held) {
        v.pending_call(c);
    }
    v.value(&d.callable);
    if let Some(Ok(x)) = &d.transfer {
        v.value(x);
    }
    v.value(&d.ret);
    for f in &d.frames {
        v.frame(f);
        // A builtin running in the suspended fiber: its `$this` is held
        // by its frame and by its arguments (`Args::this`), both on the
        // fiber's stack (php-src's one `EX(This)`).
        if f.kind() == crate::vm::FrameKind::Builtin {
            if let Some(t) = f.this() {
                v.obj(t);
            }
        }
    }
    // (Not once the request is over: a generator that ran in the fiber may
    // have gone with its frame, `object::free_native_states`.)
    if let Some((top, bottom)) = d.zend_frames().filter(|_| object::destructors_enabled()) {
        // Its frames on C's ops (`zend_unfinished_execution_gc_ex` of each,
        // a running generator's included).
        // SAFETY: the suspended fiber's frames, alive on its VM stack until
        // it resumes or is destroyed.
        unsafe {
            crate::zend_execute::zend_unfinished_execution_gc(
                top,
                bottom,
                std::ptr::null(),
                &mut |r| match r {
                    crate::zend_execute::GcRef::Value(x) => v.value(x),
                    crate::zend_execute::GcRef::Obj(o) => v.obj(o),
                    crate::zend_execute::GcRef::Array(a) => v.array(a),
                },
            );
        }
    }
    if let Some(z) = &d.zend {
        for w in &z.aliases {
            // SAFETY: an alias of a handle native code on the fiber's
            // stack holds (alive while the fiber is suspended there).
            v.obj(unsafe { &*std::ptr::from_ref(w).cast::<php_runtime::Obj>() });
        }
    }
    for o in d.nested.iter().chain(&d.target) {
        v.obj(o);
    }
}

pub(crate) fn register(vm: &mut Vm) {
    crate::gc::register_traverse_with::<FiberData>(gc_traverse);
    ClassBuilder::new("Fiber")
        .flags(cflags::FINAL | cflags::NOT_SERIALIZABLE | cflags::NO_CLONE)
        .method(
            "__construct(callable $callback)",
            flags::PUBLIC,
            fiber_construct,
        )
        .method(
            "start(@named mixed ...$args): mixed",
            flags::PUBLIC,
            fiber_start,
        )
        .method(
            "resume(mixed $value = null): mixed",
            flags::PUBLIC,
            fiber_resume,
        )
        .method(
            "throw(Throwable $exception): mixed",
            flags::PUBLIC,
            fiber_throw,
        )
        .method("getReturn(): mixed", flags::PUBLIC, fiber_get_return)
        .method("isStarted(): bool", flags::PUBLIC, fiber_is_started)
        .method("isSuspended(): bool", flags::PUBLIC, fiber_is_suspended)
        .method("isRunning(): bool", flags::PUBLIC, fiber_is_running)
        .method("isTerminated(): bool", flags::PUBLIC, fiber_is_terminated)
        .method(
            "suspend(mixed $value = null): mixed",
            flags::PUBLIC | flags::STATIC,
            fiber_suspend,
        )
        .method(
            "getCurrent(): ?Fiber",
            flags::PUBLIC | flags::STATIC,
            fiber_get_current,
        )
        // The `dtor_obj` handler. php-src has no such method; ClassBuilder
        // only wires destructors through `__destruct`.
        .method("__destruct(): void", flags::PUBLIC, fiber_destroy)
        .register(vm);
    ClassBuilder::new("FiberError")
        .extends(vm, "Error")
        .flags(cflags::FINAL)
        .method("__construct()", flags::PUBLIC, fiber_error_construct)
        .register(vm);
    // The graceful-exit unwinder: a hidden class outside the Throwable
    // hierarchy, so no `catch` matches it.
    let cls = ClassBuilder::new("GracefulExit")
        .flags(cflags::FINAL)
        .register(vm);
    vm.classes.remove(&cls.lc_name);
    vm.internal_class_gen += 1;
    vm.class_order.retain(|n| *n != cls.lc_name);
    GRACEFUL_EXIT.with(|g| *g.borrow_mut() = Some(cls));
}

/// The callable a fiber was constructed with (`None` for a non-fiber).
pub(crate) fn fiber_callable(o: &Obj) -> Option<Value> {
    object::internal::<FiberData, _>(o, |d| d.callable.clone())
}

// --- `_ZendTestFiber` (`ext/zend_test/fiber.c`) ---------------------------

fn test_fiber_construct(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let o = a.this_obj();
    let callable = a.at(0);
    let call = resolve_fiber_callable(vm, a, &callable)?;
    object::set_internal(&o, FiberData::new(call, callable, FiberKind::Test));
    Ok(Value::Null)
}

/// `delegate_transfer_result`: a fiber that terminated returns `NULL`
/// from the call that resumed it; then its `pipeTo()` target starts with
/// its return value, in the caller's context.
fn test_fiber_delegate(vm: &mut Vm, fiber: &Obj, r: VmResult<Value>) -> VmResult<Value> {
    let v = r?;
    if state_of(fiber) != FiberState::Dead {
        return Ok(v);
    }
    let Some((target, ret)) = with(fiber, |d| {
        let threw = d.threw || d.bailout;
        d.target
            .take()
            .filter(|_| !threw)
            .map(|t| (t, d.ret.clone()))
    })
    .flatten() else {
        return Ok(Value::Null);
    };
    vm.fiber_create_context(&target, vec![ret], Vec::new())?;
    let r = vm.fiber_switch_in(&target, Ok(Value::Null));
    test_fiber_delegate(vm, &target, r).map(|_| Value::Null)
}

fn test_fiber_start(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let o = a.this_obj();
    if with(&o, |d| d.is_target).unwrap_or(false) {
        return Err(vm.make_throw(
            "Error",
            "Cannot start a fiber that is the target of another fiber",
        ));
    }
    if state_of(&o) != FiberState::Init {
        return Err(vm.fiber_error("Cannot start a fiber that has already been started"));
    }
    let args: Vec<Value> = a.values.to_vec();
    let named = std::mem::take(&mut a.named);
    vm.fiber_create_context(&o, args, named)?;
    let r = vm.fiber_switch_in(&o, Ok(Value::Null));
    test_fiber_delegate(vm, &o, r)
}

fn test_fiber_resume(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let o = a.this_obj();
    if state_of(&o) != FiberState::Suspended {
        return Err(vm.make_throw("Error", "Cannot resume a fiber that is not suspended"));
    }
    let v = a.get(0).unwrap_or(Value::Null);
    let r = vm.fiber_switch_in(&o, Ok(v));
    test_fiber_delegate(vm, &o, r)
}

fn test_fiber_pipe_to(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let o = a.this_obj();
    let callable = a.at(0);
    let call = resolve_fiber_callable(vm, a, &callable)?;
    let target = object::new_object(object::class_of(&o).clone(), Vec::new());
    let mut data = FiberData::new(call, callable, FiberKind::Test);
    data.is_target = true;
    object::set_internal(&target, data);
    with(&o, |d| d.target = Some(target.clone()));
    Ok(Value::Object(target))
}

fn test_fiber_suspend(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let v = a.get(0).unwrap_or(Value::Null);
    suspend_innermost(vm, v, FiberKind::Test)
}

/// Registers `zend_test`'s `_ZendTestFiber` (`zend_test_fiber_init`): a
/// fiber class with its own active-fiber pointer, so that it and `Fiber`
/// can suspend each other's callers.
pub fn register_zend_test_fiber(vm: &mut Vm) {
    ClassBuilder::new("_ZendTestFiber")
        .flags(cflags::FINAL | cflags::NO_CLONE)
        .method(
            "__construct(callable $callback)",
            flags::PUBLIC,
            test_fiber_construct,
        )
        .method(
            "start(@named mixed ...$args): mixed",
            flags::PUBLIC,
            test_fiber_start,
        )
        .method(
            "resume(mixed $value = null): mixed",
            flags::PUBLIC,
            test_fiber_resume,
        )
        .method(
            "pipeTo(callable $callback): _ZendTestFiber",
            flags::PUBLIC,
            test_fiber_pipe_to,
        )
        .method(
            "suspend(mixed $value = null): mixed",
            flags::PUBLIC | flags::STATIC,
            test_fiber_suspend,
        )
        // The `dtor_obj` handler (`zend_test_fiber_object_destroy`).
        .method("__destruct(): void", flags::PUBLIC, fiber_destroy)
        .register(vm);
}
