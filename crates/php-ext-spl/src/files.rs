// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! `SplFileInfo` family streams as PHP resources, and the VM lent to the
//! stream layer while SPL file methods run.
//!
//! PHP registers the stream of an `SplFileObject` (and the directory
//! stream of a `DirectoryIterator`/`GlobIterator`) as an ordinary stream
//! resource flagged `PHP_STREAM_FLAG_NO_FCLOSE`: `get_resources()` lists
//! it and `fclose()` refuses it. `php-spl` keeps the streams in its object
//! state; this module parks them in `php-ext-streams` resources between
//! SPL calls ("check in", when the outermost SPL entry returns) and moves
//! them back into the state whenever SPL code accesses it ("check out",
//! through `php_spl::object::set_file_access_hook`).
//!
//! User stream wrappers run PHP code from inside the stream layer, which
//! reaches the VM through `php_ext_streams::bridge`. SPL file methods
//! therefore run inside [`bridge::run`] with a [`BridgedHost`], which
//! borrows the VM from the bridge only for the duration of each host call.

use crate::host::BridgedHost;
use php_ext_streams::{bridge, res};
use php_runtime::Kind;
use php_runtime::{RtResult, Value};
use php_spl::directory::FileState;
use php_spl::{SplHost, SplObject};
use php_streams::stream::{flags, Stream};
use php_vm::ext::VmResult;
use php_vm::Vm;
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

thread_local! {
    /// Nesting depth of SPL entries (method calls, hooks, iterator steps).
    static DEPTH: Cell<usize> = const { Cell::new(0) };
    /// The states that held a stream during the current entry, in the order
    /// it was noticed: the ones to park at its end. (Not every live state:
    /// a program may keep thousands of `SplFileInfo` objects.)
    static HOLDERS: RefCell<Vec<Weak<SplObject>>> = const { RefCell::new(Vec::new()) };
    /// Set at request shutdown: streams stay in their objects.
    static UNPARKED: Cell<bool> = const { Cell::new(false) };
    /// The live `SplFileInfo`-family states.
    static STATES: RefCell<Vec<Weak<SplObject>>> = const { RefCell::new(Vec::new()) };
}

/// Installs the check-out hook (at module startup).
pub fn install() {
    php_spl::object::set_file_access_hook(Some(on_access));
    php_spl::object::set_parked_dir_hook(Some(with_parked));
}

/// The parked directory hook: `f` on the stream in its resource.
fn with_parked(resource: &Value, f: &mut dyn FnMut(&mut Stream)) -> bool {
    let Kind::Resource(r) = resource.kind() else {
        return false;
    };
    let Some(cell) = res::cell_of(r) else {
        return false;
    };
    let Some(mut stream) = cell.get().filter(|s| !s.is_userspace()) else {
        return false;
    };
    f(&mut stream);
    true
}

/// Request startup: streams are parked in resources again (the previous
/// request of a long-running worker ended with [`shutdown`], which keeps
/// them in their objects), and nothing of that request is tracked.
pub fn request_startup() {
    UNPARKED.with(|u| u.set(false));
    DEPTH.with(|d| d.set(0));
    HOLDERS.with(|h| h.borrow_mut().clear());
    STATES.with(|s| s.borrow_mut().clear());
}

/// Request shutdown, run before the stream layer closes the remaining
/// resources: PHP flushes the output buffers (whose handlers may still
/// write to an `SplFileObject`) before it frees resources, so the streams
/// go back into their objects for good and are closed with them.
pub fn shutdown(_vm: &mut Vm) {
    UNPARKED.with(|u| u.set(true));
    let states: Vec<Rc<SplObject>> =
        STATES.with(|s| s.borrow().iter().filter_map(Weak::upgrade).collect());
    for st in states {
        let _ = st.file(|f| {
            check_out(&mut f.stream, f.stream_res.as_ref());
            check_out(&mut f.dirp, f.dir_res.as_ref());
        });
    }
}

/// The end of the request's code: nothing asks for its objects any more. Kept
/// for the next request, the list would hold the block of each of them.
pub fn forget(_vm: &mut Vm) {
    STATES.with(|s| drop(s.take()));
}

/// `spl_filesystem_object_destroy_object` (the `dtor_obj` of the
/// `SplFileInfo` family, after any `__destruct`): the directory or file
/// stream is closed when the object is released or destructed at
/// shutdown, so code that still reaches the object afterwards sees
/// "Object not initialized", and a script that got hold of the stream's
/// resource (`get_resources()`) a closed one.
pub fn destroy(vm: &mut Vm, st: &SplObject) -> VmResult<()> {
    // Inside an entry the access hook checks a parked stream out of its
    // resource, which is left empty (closed) when the stream is taken.
    let entry = enter();
    let taken = st.file(|f| {
        [
            (f.dirp.take(), f.dir_res.take()),
            (f.stream.take(), f.stream_res.take()),
        ]
    });
    drop(entry);
    let Ok(taken) = taken else {
        return Ok(());
    };
    for (stream, mut resource) in taken {
        let Some(mut stream) = stream else {
            continue;
        };
        // (`_php_stream_free`: what is buffered is written, the resource
        // closed and given back, then the stream closed.)
        let mut give_back = || {
            if let Some(Kind::Resource(r)) = resource.take().as_ref().map(Value::kind) {
                r.close();
            }
        };
        // User wrappers run PHP code from `stream_close()`.
        bridge::run(vm, || stream.close_ex_then(false, &mut give_back))?;
    }
    Ok(())
}

/// Records a new `SplFileInfo`-family state (from the `create`/`clone`
/// hooks).
pub fn track(st: &Rc<SplObject>) {
    let mut holds = false;
    let known = st.with(|s| match s {
        php_spl::SplState::File(f) => {
            f.owner = Rc::downgrade(st);
            f.noted = false;
            holds = f.stream.is_some() || f.dirp.is_some();
            true
        }
        _ => false,
    });
    if !known.unwrap_or(false) {
        return;
    }
    if holds {
        // A clone, which opened its directory before it had an object.
        let _entry = enter();
        let _ = st.file(|_| ());
    }
    STATES.with(|s| {
        let mut s = s.borrow_mut();
        if s.len() >= 64 && s.len().is_power_of_two() {
            s.retain(|w| w.strong_count() > 0);
        }
        s.push(Rc::downgrade(st));
    });
}

/// One SPL entry; the outermost one checks the streams back in on drop.
#[derive(Debug)]
pub struct Entry(());

/// Starts an SPL entry.
#[must_use]
pub fn enter() -> Entry {
    DEPTH.with(|d| d.set(d.get() + 1));
    Entry(())
}

impl Drop for Entry {
    fn drop(&mut self) {
        let depth = DEPTH.with(|d| {
            let n = d.get().saturating_sub(1);
            d.set(n);
            n
        });
        if depth != 0 {
            return;
        }
        // (Parking runs no PHP code, but takes nothing for granted: the
        // list is not borrowed meanwhile.)
        while let Some(holder) = HOLDERS.with(|h| {
            let mut h = h.borrow_mut();
            (!h.is_empty()).then(|| h.remove(0))
        }) {
            let Some(st) = holder.upgrade() else {
                continue;
            };
            // The access hook is inactive at depth 0.
            let _ = st.file(|f| {
                f.noted = false;
                if UNPARKED.with(Cell::get) {
                    return;
                }
                f.stream_res = park(f.stream.take(), f.stream_res.take());
                f.dir_res = park(f.dirp.take(), f.dir_res.take());
            });
        }
    }
}

/// The file access hook: inside an SPL entry, moves parked streams back
/// into the state.
fn on_access(f: &mut FileState, after: bool) {
    if DEPTH.with(Cell::get) == 0 {
        return;
    }
    // Only a state that holds a stream or a resource has anything to
    // park at the end of the entry: an `SplFileInfo` (most of a directory
    // walk's objects) leaves the entry clean, so it does not move every
    // live file object's streams on each method call.
    // (`after` comes only for a state left holding a stream.)
    let held = f.stream.is_some() || f.dirp.is_some();
    if after {
        note(f);
        return;
    }
    if held || f.stream_res.is_some() || f.dir_res.is_some() {
        note(f);
        check_out(&mut f.stream, f.stream_res.as_ref());
        check_out(&mut f.dirp, f.dir_res.as_ref());
    }
}

/// Notes that `f`'s object has streams to park at the end of the entry.
fn note(f: &mut FileState) {
    if !f.noted {
        f.noted = true;
        HOLDERS.with(|h| h.borrow_mut().push(f.owner.clone()));
    }
}

fn check_out(slot: &mut Option<Stream>, resource: Option<&Value>) {
    if slot.is_some() {
        return;
    }
    if let Some(Kind::Resource(r)) = resource.map(Value::kind) {
        if let Some(cell) = res::cell_of(r) {
            *slot = cell.take();
        }
    }
}

/// Moves a stream into its resource (creating the resource on first use).
/// Without a checked-out stream the resource stays while it still holds
/// its stream; one SPL released (checked out, then dropped) goes away.
fn park(stream: Option<Stream>, resource: Option<Value>) -> Option<Value> {
    let Some(mut stream) = stream else {
        return resource.filter(|r| match r.kind() {
            Kind::Resource(r) => res::cell_of(r).is_some_and(|c| !c.is_closed()),
            _ => false,
        });
    };
    if let Some(Kind::Resource(r)) = &resource.as_ref().map(Value::kind) {
        if let Some(cell) = res::cell_of(r) {
            drop(cell.replace_stream(stream));
            return resource;
        }
    }
    stream.add_flags(flags::NO_FCLOSE);
    Some(res::new_stream(stream, None))
}

/// Runs a `php-spl` call on a file object with the VM lent to the stream
/// layer (user wrappers), propagating wrapper exceptions and warnings.
pub fn run_bridged<R>(vm: &mut Vm, f: impl FnOnce(&mut dyn SplHost) -> RtResult<R>) -> VmResult<R> {
    let r = bridge::run(vm, || {
        let mut host = BridgedHost::new();
        f(&mut host)
    });
    match r {
        Err(t) => Err(t),
        Ok(r) => crate::iter::finish(vm, r),
    }
}

/// Whether `st` is the state of an iterator built around other iterators
/// (`IteratorIterator` and its subclasses, `RecursiveIteratorIterator`).
#[must_use]
pub fn is_wrapping_state(st: &SplObject) -> bool {
    st.with(|s| {
        matches!(
            s,
            php_spl::SplState::DualIt(_) | php_spl::SplState::RecursiveIt(_)
        )
    })
    .unwrap_or(false)
}

/// Whether `st` is the state of an `SplFileInfo`-family object.
#[must_use]
pub fn is_file_state(st: &SplObject) -> bool {
    st.with(|s| matches!(s, php_spl::SplState::File(_)))
        .unwrap_or(false)
}
