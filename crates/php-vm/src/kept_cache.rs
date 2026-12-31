// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! [`KeptCaches`]: what lets a part of the run-time caches outlive the
//! request that filled it.
//!
//! php-src gives every request empty run-time caches. Here the entries of
//! some sites stay (the slots from `RequestState::kept_from` on): a method call's
//! and a property access's by a literal name, whose hit is guarded by the
//! class of the object at hand, and a call's of an internal function the
//! compiler knew. An entry is an address of a class beside what the class
//! answered, so it is right for as long as
//!
//! * the address is that class's: every class the VM has made or got from a
//!   kept link is held weakly here, which keeps its memory, and so its
//!   address, from being given to another class after it is gone. The memory of the classes that went is
//!   given back from time to time, and with it a new *generation* begins;
//!   a function's kept entries are of the generation it notes
//!   (`RequestState::epoch`, [`since`]) and are cleared with the rest in another one;
//! * the class's answer depends on nothing else a later request may have
//!   otherwise, the scope that asks above all: checked when a site is
//!   filled (`zend_execute`'s `settle_kept`), and a function with an entry
//!   that is not so is cleared whole by the next request.
//!
//! A call's by name keeps the user function it found and where the function
//! table had it ([`KeptFunction`]): each request asks the table whether that
//! very function is there again, which is one load, not a search by name. Its
//! address is held as a class's is.
//!
//! A generation is one VM's: another VM has other internal classes and
//! functions.

use crate::class::Class;
use crate::func::{Fun, Func, WeakFun};
use crate::name_map::NameMap;
use crate::zend_execute::OpArray;
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

thread_local! {
    /// The generation of the VM whose request runs; 0 keeps nothing.
    static GENERATION: Cell<u32> = const { Cell::new(0) };
    /// [`since`].
    static SINCE: Cell<usize> = const { Cell::new(usize::MAX) };
    /// The last number given to a generation of any VM of the thread.
    static LAST: Cell<u32> = const { Cell::new(0) };
}

/// The running VM's generation, 0 when nothing is to be kept.
#[cfg(test)]
fn generation() -> u32 {
    GENERATION.with(Cell::get)
}

/// The first request (`request_epoch`) from which on all of the thread were
/// of the generation that is current: what a run-time cache last filled
/// then has in its kept slots is of that generation. `usize::MAX` when
/// nothing is kept.
#[inline]
pub(crate) fn since() -> usize {
    SINCE.with(Cell::get)
}

/// A number no generation had (nor a VM, [`KeptCaches::id`]); 0 once they
/// are used up.
fn new_generation() -> u32 {
    LAST.with(|last| {
        let n = last.get().checked_add(1);
        n.inspect(|&n| last.set(n)).unwrap_or(0)
    })
}

/// So many are held before the ones that are gone are looked for.
const SWEEP_AT: usize = 1024;

/// Addresses held weakly: what was there may go, its memory is not given to
/// another.
#[derive(Debug)]
struct Held<W> {
    /// All got since the last sweep, some more than once, and those alive
    /// then.
    list: RefCell<Vec<W>>,
    /// The length of the list the next sweep waits for ([`SWEEP_AT`] at
    /// least).
    sweep_at: Cell<usize>,
}

/// A held address of what may be gone.
trait Address {
    /// The address.
    fn at(&self) -> usize;
    /// Whether what was there still lives.
    fn alive(&self) -> bool;
}

impl Address for Weak<Class> {
    fn at(&self) -> usize {
        self.as_ptr() as usize
    }
    fn alive(&self) -> bool {
        self.strong_count() > 0
    }
}

impl Address for WeakFun {
    fn at(&self) -> usize {
        self.as_ptr() as usize
    }
    fn alive(&self) -> bool {
        self.strong_count() > 0
    }
}

impl<W> Default for Held<W> {
    fn default() -> Self {
        Held {
            list: RefCell::default(),
            sweep_at: Cell::new(0),
        }
    }
}

impl<W: Address> Held<W> {
    fn hold(&self, it: W) {
        let mut list = self.list.borrow_mut();
        let len = list.len();
        if len == list.capacity() {
            // (The VM's memory, not the request's, nor a script's.)
            php_memlimit::lasting(|| php_memlimit::persistent(|| list.reserve(len.max(64))));
        }
        list.push(it);
    }

    /// Lets go of the ones that are gone, once there are many to look at;
    /// whether there was one.
    fn sweep(&self) -> bool {
        self.list.borrow().len() >= self.sweep_at.get().max(SWEEP_AT) && self.sweep_now()
    }

    /// [`sweep`](Self::sweep), however few there are.
    fn sweep_now(&self) -> bool {
        let mut list = self.list.borrow_mut();
        let mut gone = false;
        // (Frees memory another request allocated: not this one's usage.)
        php_memlimit::persistent(|| {
            list.retain(|c| {
                let alive = c.alive();
                gone |= !alive;
                alive
            });
        });
        list.sort_unstable_by_key(Address::at);
        list.dedup_by_key(|c| c.at());
        self.sweep_at.set(list.len() * 2);
        gone
    }
}

/// The two kept words of a call's site by name (`ZEND_INIT_FCALL_BY_NAME`):
/// the user function an earlier request found, its address in the low 48
/// bits and its place in the function table above them, and its op array.
/// Zeros: none.
#[derive(Clone, Copy)]
#[repr(C)]
pub(crate) struct KeptFunction {
    function: u64,
    op_array: *const OpArray,
}

/// The bits of an address in [`KeptFunction::function`].
const ADDRESS_BITS: u32 = 48;

impl KeptFunction {
    /// The op array, if this request's function table has the function where
    /// it was: it is then declared, under the name it was found by, as a
    /// function is only ever declared under its own.
    #[inline(always)]
    pub(crate) fn declared(self, functions: &NameMap<Func>) -> Option<*const OpArray> {
        // (The address is compared, not read: the function may be gone.)
        #[allow(clippy::cast_possible_truncation)] // 16 bits
        let place = (self.function >> ADDRESS_BITS) as usize;
        let address = self.function & ((1 << ADDRESS_BITS) - 1);
        match functions.at(place) {
            Some(Func::User(f)) if Fun::as_ptr(f) as u64 == address => Some(self.op_array),
            _ => None,
        }
    }
}

/// A VM's generation and the classes and functions whose addresses it holds
/// (see the module's comment).
#[derive(Debug)]
pub(crate) struct KeptCaches {
    /// The VM's number, which no other VM of the thread has.
    id: u32,
    generation: Cell<u32>,
    /// `Vm::internal_fn_gen` as of the generation.
    internal_fn_gen: Cell<u64>,
    classes: Held<Weak<Class>>,
    functions: Held<WeakFun>,
}

impl Default for KeptCaches {
    fn default() -> Self {
        KeptCaches {
            id: new_generation(),
            generation: Cell::new(0),
            internal_fn_gen: Cell::new(0),
            classes: Held::default(),
            functions: Held::default(),
        }
    }
}

impl KeptCaches {
    /// Holds the address of `cls`, whose link the thread kept and hands out
    /// to this VM: another one may have made it. `held_by` is the link's
    /// note of the last VM it was handed out to, 0 at first.
    #[inline]
    pub(crate) fn class_handed_out(&self, cls: &Rc<Class>, held_by: &Cell<u32>) {
        if held_by.get() != self.id || self.id == 0 {
            held_by.set(self.id);
            self.class_made(cls);
        }
    }

    /// Holds the address of `cls`, a class just made.
    #[cold]
    #[inline(never)]
    pub(crate) fn class_made(&self, cls: &Rc<Class>) {
        self.classes.hold(Rc::downgrade(cls));
    }

    /// What a call's site by name keeps of the function at `place` of the
    /// table, whose address is held from now on; `None` when it is no user
    /// function with an op array, or doesn't fit in the word.
    #[cold]
    #[inline(never)]
    pub(crate) fn hold_function(
        &self,
        functions: &NameMap<Func>,
        place: usize,
    ) -> Option<KeptFunction> {
        let Some(Func::User(f)) = functions.at(place) else {
            return None;
        };
        let op_array = std::ptr::from_ref(f.zend_op_array()?);
        let address = crate::func::Fun::as_ptr(f) as u64;
        let place = u64::from(u16::try_from(place).ok()?);
        if self.id == 0 || address >> ADDRESS_BITS != 0 {
            return None;
        }
        // (One in the script cache's segment stays there until a new generation
        // begins: `Vm::give_up_scripts`.)
        if !f.is_for_all() && f.held_by.get() != self.id {
            f.held_by.set(self.id);
            self.functions.hold(Fun::downgrade(f));
        }
        Some(KeptFunction {
            function: address | place << ADDRESS_BITS,
            op_array,
        })
    }

    /// A request of the VM begins, with internal functions as of
    /// `internal_fn_gen`. No code of the VM runs now, so the addresses of
    /// what is gone may be given up, in a new generation.
    pub(crate) fn activate(&self, internal_fn_gen: u64) {
        let swept = self.classes.sweep() | self.functions.sweep();
        self.begin(internal_fn_gen, swept);
    }

    /// What the thread kept of its scripts was given up, at the start of a
    /// request: the addresses of their classes and functions are, too, and
    /// with them their memory.
    pub(crate) fn restart(&self) {
        self.classes.sweep_now();
        self.functions.sweep_now();
        // (Of the functions in the segment nothing was held.)
        self.start_over();
    }

    /// A new generation begins with this request: addresses it may know are
    /// given up. (No code of the VM has run in it.)
    pub(crate) fn start_over(&self) {
        self.begin(self.internal_fn_gen.get(), true);
    }

    fn begin(&self, internal_fn_gen: u64, swept: bool) {
        let internal = self.internal_fn_gen.replace(internal_fn_gen) != internal_fn_gen;
        if swept || internal {
            self.generation.set(0);
        }
        if self.generation.get() == 0 {
            self.generation.set(new_generation());
        }
        let generation = self.generation.get();
        if generation == 0 {
            SINCE.with(|s| s.set(usize::MAX));
        } else if GENERATION.with(Cell::get) != generation {
            SINCE.with(|s| s.set(crate::zend_execute::request_epoch()));
        }
        GENERATION.with(|g| g.set(generation));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A generation lasts until a class's address is given up or an
    /// internal function changes; two VMs never share one.
    #[test]
    fn a_generation_ends_with_an_address() {
        let vm = crate::Vm::new(&crate::VmOptions::default(), Box::new(std::io::sink()));
        let alive = vm.classes.get(b"exception".as_slice()).cloned();
        let alive = alive.expect("a builtin class");
        let kept = KeptCaches::default();
        kept.activate(7);
        let first = generation();
        assert_ne!(first, 0);
        for _ in 0..SWEEP_AT {
            kept.class_made(&alive);
        }
        // (All are alive: nothing is given up; one hold of each is enough.)
        kept.activate(7);
        assert_eq!(generation(), first);
        assert_eq!(kept.classes.list.borrow().len(), 1);
        kept.activate(8);
        let second = generation();
        assert_ne!(second, first);
        kept.classes.list.borrow_mut().push(Weak::new());
        kept.activate(8);
        assert_eq!(generation(), second, "too few to look at");
        for _ in 0..SWEEP_AT {
            kept.class_made(&alive);
        }
        kept.activate(8);
        let third = generation();
        assert!(third != second && third != first);
        assert_eq!(kept.classes.list.borrow().len(), 1);
        // What was filled in another VM's requests is not kept, nor what
        // was before them.
        let other = KeptCaches::default();
        crate::zend_execute::next_request_epoch();
        let epoch = crate::zend_execute::request_epoch();
        assert!(since() < epoch);
        other.activate(8);
        assert_ne!(generation(), third);
        assert_eq!(since(), epoch);
        crate::zend_execute::next_request_epoch();
        other.activate(8);
        assert_eq!(since(), epoch);
        // A link's class is held once by the VM it is handed out to.
        let held_by = Cell::new(0);
        for (vm, held) in [(&kept, 2), (&kept, 2), (&other, 1), (&other, 1)] {
            vm.class_handed_out(&alive, &held_by);
            assert_eq!(vm.classes.list.borrow().len(), held);
        }
        kept.activate(8);
        assert_eq!(generation(), third);
    }

    /// A site's function is the request's only while the table has that very
    /// function at the place it was found, and its address is held once.
    #[test]
    fn a_kept_function_is_asked_of_its_place() {
        let mut vm = crate::Vm::new(&crate::VmOptions::default(), Box::new(std::io::sink()));
        vm.run_script(b"<?php function f() {} function g() {}", "t.php");
        let kept = KeptCaches::default();
        let place = |vm: &crate::Vm, n: &[u8]| vm.functions.position(n).expect("declared");
        let (f, g) = (place(&vm, b"f"), place(&vm, b"g"));
        let of_f = kept.hold_function(&vm.functions, f).expect("kept");
        let of_g = kept.hold_function(&vm.functions, g).expect("kept");
        kept.hold_function(&vm.functions, g).expect("kept");
        assert_eq!(kept.functions.list.borrow().len(), 2);
        assert!(kept.hold_function(&vm.functions, 0).is_none(), "internal");
        assert!(kept.hold_function(&vm.functions, usize::MAX).is_none());
        let op_array = |n: &[u8]| match vm.functions.get(n) {
            Some(Func::User(u)) => u.zend_op_array().map(std::ptr::from_ref),
            _ => None,
        };
        assert_eq!(of_f.declared(&vm.functions), op_array(b"f"));
        assert_eq!(of_g.declared(&vm.functions), op_array(b"g"));
        assert!(of_f.declared(&vm.functions).is_some());
        // Another function at the place (g goes where f was), or none.
        vm.functions.remove(b"f".as_slice());
        assert!(of_f.declared(&vm.functions).is_none());
        assert!(of_g.declared(&vm.functions).is_none());
        // An empty site.
        let none = KeptFunction {
            function: 0,
            op_array: std::ptr::null(),
        };
        assert!(none.declared(&vm.functions).is_none());
    }
}
