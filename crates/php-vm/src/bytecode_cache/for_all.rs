// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! The functions that lie in the script cache's segment, once for all
//! processes ([`super::lists`] writes them), and what each process has of its
//! own of one: its op array, whose run-time cache is the process's, and its
//! static variables. They are made when the function is first asked for them
//! and found by its number (`ZEND_MAP_PTR`).
//!
//! What lies in the segment goes with a restart of the cache. No process waits
//! for another there: a restart waits for the requests that run, and each
//! process gives up what it has of those functions before its next request
//! runs code ([`crate::Vm::forget_shared_functions`]). Until then its handles
//! point to memory that may be another script's; dropping them does not look
//! there ([`crate::func::Handle`]).

use super::body::{lost, Shared, SharedImage, Stored};
use super::codec::DecodeError;
use crate::fun::take_back;
use crate::func::{Statics, UserFunction};
use crate::zend_execute::OpArray;
use php_runtime::ZStr;
use rustc_hash::FxHashMap;
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

/// Where the op array of a function in the segment is read from.
pub(crate) struct InImage {
    pub(super) function: *const UserFunction,
    /// The address of the image, and its bytes within the image's body.
    pub(super) image: usize,
    pub(super) at: u32,
    pub(super) len: u32,
    /// Whether it has the function's declarations, and its static variables.
    pub(super) decls: bool,
    pub(super) statics: bool,
}

impl InImage {
    /// The function's op array: the process's own.
    pub(super) fn op_array(&self) -> Option<&OpArray> {
        // SAFETY: written into the block of this, whose reader has it.
        unsafe { &*self.function }.zend_op_array()
    }
}

/// What a process has of its own of a function in the segment. (The op array
/// first: the function's place in the table has its address.)
#[repr(C)]
struct Own {
    op_array: OpArray,
    statics: Statics,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::offset_of!(Own, op_array) == 0 && size_of::<Own>() <= 224);

/// Held by each unit with functions in the segment.
#[derive(Debug)]
pub(crate) struct Lease(());

impl Drop for Lease {
    fn drop(&mut self) {
        // (Perhaps at thread exit.)
        let _ = GONE.try_with(|g| g.set(true));
    }
}

/// An image whose functions this thread knows.
struct Known {
    image: Rc<SharedImage>,
    units: Weak<Lease>,
    /// The numbers of the functions with an [`Own`].
    own: Vec<u32>,
}

/// The place of each compiled variable by its name.
type Names = FxHashMap<ZStr, u32>;

thread_local! {
    /// By the address of the image.
    static IMAGES: RefCell<FxHashMap<usize, Known>> = RefCell::default();
    /// Whether a [`Lease`] went since the last [`sweep`].
    static GONE: Cell<bool> = const { Cell::new(false) };
    /// The [`Names`] of functions in the segment, by the address of these.
    static NAMES: RefCell<FxHashMap<usize, Rc<Names>>> = RefCell::default();
    /// The static variables of a function without a body.
    static NO_STATICS: &'static Statics = Box::leak(Box::default());
}

/// What a unit holds as long as it has functions of `image`.
pub(super) fn lease(image: &Rc<SharedImage>) -> Rc<Lease> {
    IMAGES.with(|i| {
        let mut images = i.borrow_mut();
        let known = images.entry(image.key()).or_insert_with(|| Known {
            image: image.clone(),
            units: Weak::new(),
            own: Vec::new(),
        });
        known.units.upgrade().unwrap_or_else(|| {
            let lease = Rc::new(Lease(()));
            known.units = Rc::downgrade(&lease);
            lease
        })
    })
}

/// The op array of `f`, a function in the segment, made now; `None` when it
/// has no body.
#[cold]
#[inline(never)]
pub(crate) fn op_array(f: &UserFunction) -> Option<&OpArray> {
    let there = f.code.zend.in_image()?;
    // (Not the request's memory.)
    let own = php_memlimit::persistent(|| {
        let known = IMAGES.with(|i| i.borrow().get(&there.image).map(|k| k.image.clone()));
        let stored = Stored {
            image: known.unwrap_or_else(|| lost(&DecodeError("no unit has it"))),
            at: there.at,
            len: there.len,
            shared: Shared {
                decls: there.decls.then(|| f.code.decls.clone()),
                arg_info: f.params.clone(),
                return_type: f.return_type.clone(),
            },
            statics_of: if there.statics { f } else { std::ptr::null() },
        };
        let op_array = *stored.read().unwrap_or_else(|e| lost(&e));
        let statics = Statics::default();
        let own = Box::into_raw(Box::new(Own { op_array, statics }));
        f.number().note(own.cast_const().cast());
        IMAGES.with(|i| {
            if let Some(known) = i.borrow_mut().get_mut(&there.image) {
                known.own.push(f.number().get());
            }
        });
        own
    });
    // SAFETY: just made; it stays until `free`, before which nothing has its
    // address any more.
    Some(unsafe { &(*own).op_array })
}

/// The static variables of `f`, a function in the segment, if it was asked for
/// them or its op array.
pub(crate) fn statics_made(f: &UserFunction) -> Option<&Statics> {
    let own = f.number().own().cast::<Own>();
    // SAFETY: null, or what `op_array` made.
    unsafe { own.as_ref() }.map(|own| &own.statics)
}

/// [`statics_made`], made if need be.
pub(crate) fn statics(f: &UserFunction) -> &Statics {
    let _ = f.zend_op_array();
    statics_made(f).unwrap_or_else(|| NO_STATICS.with(|none| *none))
}

/// The place of the variable `name` of a function in the segment.
pub(crate) fn cv_named(of: &crate::opcode::OpArray, name: &[u8]) -> Option<u32> {
    let names = NAMES.with(|n| {
        let mut known = n.borrow_mut();
        let key = std::ptr::from_ref(of) as usize;
        php_memlimit::persistent(|| {
            known
                .entry(key)
                .or_insert_with(|| of.names().into())
                .clone()
        })
    });
    names.get(name).copied()
}

/// Frees what the thread has of its own of the functions of units that are
/// gone; whether there was something. For the start of a request: no code
/// runs, and nothing else of the last one is left that has an address of it.
pub(crate) fn sweep() -> bool {
    if !GONE.replace(false) {
        return false;
    }
    let gone: Vec<u32> = IMAGES.with(|i| {
        let mut images = i.borrow_mut();
        let gone = images.values_mut().filter(|k| k.units.strong_count() == 0);
        // (The image stays known: a class of another script may have a method
        // of these until it is linked again.)
        gone.flat_map(|k| std::mem::take(&mut k.own)).collect()
    });
    free(&gone);
    !gone.is_empty()
}

/// Forgets all functions in the segment and frees what the thread has of its
/// own of them. As [`sweep`], after the units and links that had them went.
pub(crate) fn give_up() {
    php_memlimit::persistent(|| {
        let images = IMAGES.take();
        for known in images.into_values() {
            free(&known.own);
        }
        NAMES.take();
    });
}

fn free(numbers: &[u32]) {
    php_memlimit::persistent(|| {
        for &n in numbers {
            let own = take_back(n).cast_mut().cast::<Own>();
            if !own.is_null() {
                // SAFETY: made by `op_array` and not found any more.
                drop(unsafe { Box::from_raw(own) });
            }
        }
    });
}
