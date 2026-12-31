// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! What a thread keeps of the scripts in opcache's segment, code, literal
//! arrays and linked classes, is made in a heap of its own
//! ([`php_memlimit::kept`]) and given up as a whole after a restart of the
//! cache ([`Vm::give_up_scripts`]).
//!
//! Only the literal arrays could dangle: nothing counts who has one
//! (`GC_IMMUTABLE`). They are listed as they are made
//! ([`php_runtime::free_kept_arrays`]). Everything else is counted, and what
//! something still holds stays, at the price of its memory.
//!
//! What preloading declares outlives every restart: it is made while the
//! switch is off, and so are the links of its classes.

use crate::Vm;
use std::cell::Cell;

thread_local! {
    /// Whether what is made of scripts goes to the kept heap.
    static ON: Cell<bool> = const { Cell::new(false) };
}

/// Says for the request that begins whether opcache keeps its scripts.
pub fn keep_scripts_apart(on: bool) {
    if on {
        php_runtime::string::set_lasting_hook(|f| php_memlimit::lasting(f));
    }
    ON.with(|o| o.set(on));
}

/// The switch off until this is dropped.
pub(crate) struct Off(bool);

impl Off {
    pub(crate) fn new() -> Self {
        Off(ON.with(|o| o.replace(false)))
    }
}

impl Drop for Off {
    fn drop(&mut self) {
        ON.with(|o| o.set(self.0));
    }
}

fn is_on() -> bool {
    ON.with(Cell::get) && !Vm::is_preloading()
}

/// Runs `f`, which makes something of a script that is kept with it.
pub fn of_a_script<R>(f: impl FnOnce() -> R) -> R {
    if is_on() {
        php_memlimit::kept(f)
    } else {
        f()
    }
}

/// [`of_a_script`] for what a class or function has made of itself when it is
/// first needed: a preloaded or an internal one keeps it over every restart.
pub(crate) fn with_its_owner<R>(f: impl FnOnce() -> R) -> R {
    if is_on() {
        php_memlimit::with_script(f)
    } else {
        f()
    }
}

/// [`of_a_script`] for compiling a script.
pub fn compiling_a_script<R>(f: impl FnOnce() -> R) -> R {
    if is_on() {
        php_memlimit::kept_compile(f)
    } else {
        f()
    }
}

impl Vm {
    /// Gives up everything the thread keeps of the scripts in opcache's
    /// segment, at the start of a request, before any of its code ran:
    /// `units` drops the units the cache's binding has: all of them, or all
    /// but those that were made since there were `but_since` literal arrays
    /// ([`php_runtime::kept_array_count`]), which then stay with their arrays.
    /// (Nothing of a unit that stays leads to another script's arrays: the
    /// links of its classes go like all others, and of a run-time cache only
    /// addresses of classes outlive a request, see [`crate::kept_cache`]. So
    /// it is with what is preloaded, too.)
    pub fn give_up_scripts(&mut self, but_since: Option<usize>, units: impl FnOnce()) {
        debug_assert!(!Vm::is_preloading(), "a restart while preloading");
        self.forget_name_addresses();
        // Only a request's startup comes here, and what the last one had is
        // gone (its shutdown functions, destructors, output callbacks and
        // fibers ran before [`Vm::request_reset`]). Should code still run,
        // or an object be left, nothing is freed.
        let running = !self.current_execute_data.is_null() || !self.frames.is_empty();
        debug_assert!(!running, "scripts given up under running code");
        debug_assert!(
            crate::object::live_objects().is_empty(),
            "scripts given up while a request has objects"
        );
        if running {
            return units();
        }
        #[cfg(debug_assertions)]
        let (classes, mut emptied) = (crate::classlink::linked_classes(), Vec::new());
        php_memlimit::kept_restart(|| {
            units();
            crate::classlink::give_up_links();
            if but_since.is_none() {
                crate::bytecode_cache::for_all::give_up();
            } else {
                crate::bytecode_cache::for_all::sweep();
            }
            crate::bytecode_cache::body::forget_images();
            self.kept_caches.restart();
            // SAFETY: only the scripts' code and classes had the arrays, and
            // values of requests, which are over.
            unsafe {
                match but_since {
                    None => php_runtime::free_kept_arrays(0),
                    Some(first) => php_runtime::free_first_kept_arrays(first),
                }
            }
            #[cfg(debug_assertions)]
            emptied.extend(classes.into_iter().filter_map(emptied_class));
        });
        // Nothing is left but the bare memory of a class that a type or a cache
        // which lasts knows weakly (the parameter of a preloaded function): one
        // block each at most, until that looks for the class again.
        #[cfg(debug_assertions)]
        if but_since.is_none() {
            let mut left = php_memlimit::left_of_scripts();
            left.retain(|(at, _)| !emptied.contains(at));
            debug_assert!(left.is_empty(), "left of scripts given up: {left:?}");
        }
    }
}

/// The address of the memory of `class`, if nothing has the class any more.
#[cfg(debug_assertions)]
fn emptied_class(class: std::rc::Weak<crate::class::Class>) -> Option<usize> {
    use std::alloc::Layout;
    // (An `Rc`'s two counts are before what it has.)
    let counts = Layout::new::<[usize; 2]>();
    let (_, before) = counts.extend(Layout::new::<crate::class::Class>()).ok()?;
    (class.strong_count() == 0).then(|| class.as_ptr().addr() - before)
}
