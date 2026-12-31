// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! [`LookupMemo`]: what the member tables of the classes answered, kept
//! from one request to the next.
//!
//! Every call and property site starts a request with an empty run-time
//! cache, so its first run asks the object's class: a warm framework page
//! does so thousands of times, and gets the answers of the page before, as
//! linked classes and cached scripts outlive the request. One such lookup
//! reads the name's hash, the class, its table's index and slot, the
//! method, its function, its code and its op array, each a cache line of
//! its own and most of them cold. An entry here is half a line, found by
//! the addresses of the class and of the name without reading either.
//!
//! What makes an entry safe to keep:
//!
//! * the class is held weakly, which keeps its address from being given to
//!   another class; a class asked about is alive (an object or the caller
//!   has it), and its tables never change once it is linked;
//! * the name is one whose word stands for it as long as the thread lives
//!   ([`ZStr::is_permanent`]); lookups by other names are not kept. The
//!   strings in opcache's segment are such, but for a restart, which gives
//!   their places to others: then everything here is forgotten
//!   ([`Vm::forget_name_addresses`](crate::Vm::forget_name_addresses));
//! * whatever the answer depends on besides the two (who asks, for what) is
//!   in the entry, for the reader to test.

#![allow(clippy::inline_always)] // each a load or two on the way of a call

use crate::class::Class;
use crate::zend_execute::InternalFunction;
use php_runtime::ZStr;
use std::cell::{Cell, OnceCell};
use std::rc::{Rc, Weak};

/// The answer holds whichever scope asks.
pub(crate) const ANY_SCOPE: usize = 1;
/// Of a method: it is static.
pub(crate) const STATIC: usize = 2;
/// Of a property: it may be written as it is read (not readonly, no set
/// visibility of its own).
pub(crate) const WRITE: usize = 2;
/// The bits below a class's address in [`Entry::scope`].
const BITS: usize = ANY_SCOPE | STATIC | WRITE;

const _: () = assert!(align_of::<Class>() > BITS);

/// The number of sets, a power of two. (A page of a framework asks some
/// two thousand different questions; an entry nobody asks for costs no
/// cache line, so room is cheaper than a second lookup.)
const SETS: usize = 1 << SETS_LOG2;
const SETS_LOG2: u32 = 11;

/// One remembered answer.
#[derive(Debug)]
#[repr(C)]
pub(crate) struct Entry {
    /// `Rc::as_ptr` of the class, which the entry holds weakly
    /// (`Weak::into_raw`); 0 while the entry is empty.
    class: Cell<usize>,
    /// The name's word ([`ZStr::identity`]).
    name: Cell<usize>,
    answer: Cell<u64>,
    /// The scope the answer is for, and the [`BITS`].
    scope: Cell<usize>,
}

impl Entry {
    #[inline(always)]
    fn is(&self, class: usize, name: usize) -> bool {
        self.name.get() == name && self.class.get() == class
    }

    fn set(&self, class: usize, name: usize, answer: u64, scope: usize) {
        self.class.set(class);
        self.name.set(name);
        self.answer.set(answer);
        self.scope.set(scope);
    }

    /// The answer, as [`LookupMemo::put`] was given it.
    #[inline(always)]
    pub(crate) fn answer(&self) -> u64 {
        self.answer.get()
    }

    /// Whether `bit` ([`ANY_SCOPE`], [`STATIC`], [`WRITE`]) is set.
    #[inline(always)]
    pub(crate) fn has(&self, bit: usize) -> bool {
        self.scope.get() & bit != 0
    }

    /// The class [`LookupMemo::put`] was given as the scope.
    #[inline(always)]
    pub(crate) fn scope(&self) -> *const Class {
        (self.scope.get() & !BITS) as *const Class
    }
}

/// The entries a class and a name can be in: one cache line.
#[derive(Debug)]
#[repr(C, align(64))]
struct Set([Entry; 2]);

#[derive(Debug)]
struct Sets([Set; SETS]);

/// Answers by class and member name (see the module's comment). Without
/// memory of its own until the first [`LookupMemo::put`].
#[derive(Debug, Default)]
pub(crate) struct LookupMemo(OnceCell<Box<Sets>>);

impl LookupMemo {
    /// The set of a class's and a name's address, by the top bits of a
    /// product, which depend on all of theirs.
    #[inline(always)]
    #[allow(clippy::cast_possible_truncation)] // `SETS_LOG2` bits are left
    fn place(class: usize, name: usize) -> usize {
        let mixed = (class as u64).rotate_left(20) ^ name as u64;
        (mixed.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> (u64::BITS - SETS_LOG2)) as usize
    }

    /// What was remembered of `name` in class `cls`.
    #[inline(always)]
    pub(crate) fn get(&self, cls: &Rc<Class>, name: &ZStr) -> Option<&Entry> {
        let sets: &Sets = self.0.get()?;
        let (class, name) = (Rc::as_ptr(cls) as usize, name.identity().0);
        let set = &sets.0[Self::place(class, name)].0;
        set.iter().find(|e| e.is(class, name))
    }

    /// Remembers `answer` for `name` in class `cls`, for the scope and with
    /// the bits in `scope`, in place of what it had for them. A name that
    /// is not permanent is not kept.
    #[cold]
    #[inline(never)]
    pub(crate) fn put(&self, cls: &Rc<Class>, name: &ZStr, answer: u64, scope: usize) {
        if !name.is_permanent() {
            return;
        }
        // SAFETY: zeros are empty entries, cells of integers.
        let sets: &Sets = self.0.get_or_init(|| unsafe { zeroed_table() });
        let (class, name) = (Rc::as_ptr(cls) as usize, name.identity().0);
        let [newest, oldest] = &sets.0[Self::place(class, name)].0;
        if let Some(e) = [newest, oldest].into_iter().find(|e| e.is(class, name)) {
            e.set(class, name, answer, scope);
            return;
        }
        let gone = oldest.class.get();
        oldest.set(
            newest.class.get(),
            newest.name.get(),
            newest.answer.get(),
            newest.scope.get(),
        );
        // (The class's own address: `Weak::into_raw` gives what `as_ptr` does.)
        newest.set(
            Weak::into_raw(Rc::downgrade(cls)) as usize,
            name,
            answer,
            scope,
        );
        release(gone);
    }

    /// Forgets every answer.
    fn clear(&self) {
        if let Some(sets) = self.0.get() {
            for e in sets.0.iter().flat_map(|s| &s.0) {
                e.name.set(0);
                release(e.class.replace(0));
            }
        }
    }
}

impl crate::Vm {
    /// Forgets what is known by the address of a name, before a permanent
    /// string's address may be another string's: opcache's segment is
    /// restarted, or used no more.
    pub fn forget_name_addresses(&mut self) {
        self.method_memo.clear();
        self.prop_memo.clear();
        self.function_memo.clear();
        self.classes.forget_asked();
        crate::taken::forget();
        LOWER.with(|table| {
            for (known, _) in table.get().into_iter().flat_map(|t| t.iter()) {
                known.set(0);
            }
        });
    }
}

impl crate::Vm {
    /// Forgets the functions that lie in the script cache's segment, before a
    /// request runs code after a restart: they are other scripts' by now. The
    /// units that had them are gone already.
    pub fn forget_shared_functions(&mut self) {
        crate::classlink::drop_links_of_no_script();
        crate::bytecode_cache::for_all::give_up();
        self.forget_name_addresses();
        self.kept_caches.start_over();
    }

    /// The same for the functions of units that went for another reason (a
    /// script that changed). For the start of a request.
    pub(crate) fn forget_functions_of_gone_units(&mut self) {
        if crate::bytecode_cache::for_all::sweep() {
            self.forget_name_addresses();
            self.kept_caches.start_over();
        }
    }
}

/// Gives up an entry's hold on its class. (Of a class that is gone this
/// frees memory another request allocated: not this one's usage.)
pub(crate) fn release(class: usize) {
    if class != 0 {
        // SAFETY: an entry's class word is what `Weak::into_raw` gave, and
        // the entry that held it holds it no more.
        php_memlimit::persistent(|| drop(unsafe { Weak::from_raw(class as *const Class) }));
    }
}

/// An empty table, outside the request's memory; its pages are touched only
/// as entries are made.
///
/// # Safety
/// `T` has a size, and zeros are a value of it.
#[allow(clippy::cast_ptr_alignment)] // allocated with the table's layout
pub(crate) unsafe fn zeroed_table<T>() -> Box<T> {
    let layout = std::alloc::Layout::new::<T>();
    php_memlimit::persistent(|| {
        // SAFETY: the caller's; the box frees the block with the same
        // layout.
        unsafe {
            let p = std::alloc::alloc_zeroed(layout).cast::<T>();
            if p.is_null() {
                std::alloc::handle_alloc_error(layout);
            }
            Box::from_raw(p)
        }
    })
}

impl Drop for LookupMemo {
    fn drop(&mut self) {
        self.clear();
    }
}

/// The number of [`FunctionMemo`]'s entries, a power of two.
const FUNCTIONS: usize = 1 << FUNCTIONS_LOG2;
const FUNCTIONS_LOG2: u32 = 10;

/// The internal function a name of the scripts stands for.
#[derive(Debug)]
#[repr(C)]
pub(crate) struct FunctionEntry {
    /// The name's word ([`ZStr::identity`]); 0 (no string's) while empty.
    name: Cell<usize>,
    /// The function's record, which lives as long as the VM.
    record: Cell<*const InternalFunction>,
    /// `Vm::internal_fn_gen` when it was found.
    generation: Cell<u64>,
    /// The name's tag in the function table (`name_map::tag_of`).
    tag: Cell<u32>,
    /// The function is the global one a namespaced name falls back to,
    /// while there is no function of the name itself.
    fallback: Cell<bool>,
}

impl FunctionEntry {
    /// The function's record.
    #[inline(always)]
    pub(crate) fn record(&self) -> *const InternalFunction {
        self.record.get()
    }

    /// The name's tag in the function table.
    #[inline(always)]
    pub(crate) fn tag(&self) -> u32 {
        self.tag.get()
    }

    /// Whether the function is the global one for a namespaced name.
    #[inline(always)]
    pub(crate) fn is_fallback(&self) -> bool {
        self.fallback.get()
    }
}

/// The internal functions the call sites' names were found to be, kept from
/// one request to the next like [`LookupMemo`]'s answers and found by the
/// name's address alone. An entry holds as long as no internal function
/// came or went (`Vm::internal_fn_gen`: a user function takes no internal
/// one's name); of a namespaced name, the reader asks the table whether the
/// request declared a function of it.
#[derive(Debug, Default)]
pub(crate) struct FunctionMemo(OnceCell<Box<[FunctionEntry; FUNCTIONS]>>);

impl FunctionMemo {
    #[inline(always)]
    #[allow(clippy::cast_possible_truncation)] // `FUNCTIONS_LOG2` bits are left
    fn place(name: usize) -> usize {
        ((name as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> (u64::BITS - FUNCTIONS_LOG2)) as usize
    }

    /// What was remembered of `name` in `generation`.
    #[inline(always)]
    pub(crate) fn get(&self, name: &ZStr, generation: u64) -> Option<&FunctionEntry> {
        let table: &[FunctionEntry; FUNCTIONS] = self.0.get()?;
        let name = name.identity().0;
        let e = &table[Self::place(name)];
        (e.name.get() == name && e.generation.get() == generation).then_some(e)
    }

    /// Remembers that `name` is the function of `record`, itself or (with
    /// `fallback`) for want of a function of its own. A name that is not
    /// permanent is not kept.
    #[cold]
    #[inline(never)]
    pub(crate) fn put(
        &self,
        name: &ZStr,
        generation: u64,
        record: *const InternalFunction,
        fallback: bool,
    ) {
        if !name.is_permanent() {
            return;
        }
        // SAFETY: zeros are empty entries: cells of integers, a null
        // pointer and `false`.
        let table: &[FunctionEntry; FUNCTIONS] = self.0.get_or_init(|| unsafe { zeroed_table() });
        let word = name.identity().0;
        let e = &table[Self::place(word)];
        e.name.set(word);
        e.record.set(record);
        e.generation.set(generation);
        e.tag.set(crate::name_map::tag_of(name.hash_value()));
        e.fallback.set(fallback);
    }

    /// Forgets every name.
    fn clear(&self) {
        for e in self.0.get().into_iter().flat_map(|t| t.iter()) {
            e.name.set(0);
        }
    }
}

/// The number of names [`lower_tag`] remembers, a power of two.
const LOWER_TAGS: usize = 1 << LOWER_TAGS_LOG2;
const LOWER_TAGS_LOG2: u32 = 10;

/// A permanent name's word ([`ZStr::identity`]; 0, no string's, while the
/// entry is empty) and the tag of its lower case (`name_map::tag_of`).
type LowerTag = (Cell<usize>, Cell<u32>);

thread_local! {
    /// The names [`lower_tag`] was asked for. Neither the word nor the
    /// letters of a permanent string ever change: an entry is good for the
    /// thread's life, or until [`crate::Vm::forget_name_addresses`].
    static LOWER: OnceCell<Box<[LowerTag; LOWER_TAGS]>> = const { OnceCell::new() };
}

/// The tag a table of lower-case names (`name_map::NameMap`) has for
/// `name`, without the backslash it may start with: a permanent string is
/// read, lower-cased and hashed for it once.
#[allow(clippy::cast_possible_truncation)] // `LOWER_TAGS_LOG2` bits are left
pub(crate) fn lower_tag(name: &ZStr) -> u32 {
    let word = name.identity().0;
    let mixed = (word as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    let at = (mixed >> (u64::BITS - LOWER_TAGS_LOG2)) as usize;
    LOWER.with(|table| {
        if let Some((known, tag)) = table.get().map(|t| &t[at]) {
            if known.get() == word {
                return tag.get();
            }
        }
        let bytes = name.as_bytes();
        let bytes = bytes.strip_prefix(b"\\").unwrap_or(bytes);
        let tag = crate::classlink::with_lc(bytes, |lc| {
            crate::name_map::tag_of(php_runtime::string::hash_of(lc))
        });
        if name.is_permanent() {
            // SAFETY: zeros are empty entries, cells of integers.
            let (known, kept) = &table.get_or_init(|| unsafe { zeroed_table() })[at];
            known.set(word);
            kept.set(tag);
        }
        tag
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A name's lower-case tag, worked out and remembered.
    #[test]
    fn a_name_has_the_tag_of_its_lower_case() {
        let lower = ZStr::from("app\\a_function_of_some_length");
        let tag = crate::name_map::tag_of(lower.hash_value());
        let name = ZStr::intern_permanent(b"App\\A_Function_Of_Some_Length".as_slice());
        let counted = ZStr::new(b"App\\A_Function_Of_Some_Length".as_slice());
        let global = ZStr::intern_permanent(b"\\App\\A_Function_Of_Some_Length".as_slice());
        for n in [&name, &counted, &name, &lower, &name, &global, &global] {
            assert_eq!(lower_tag(n), tag);
        }
    }

    #[test]
    fn an_entry_is_half_a_line() {
        #[cfg(target_pointer_width = "64")]
        assert_eq!(size_of::<Entry>(), 32);
        assert_eq!(size_of::<Set>(), 64);
        #[cfg(target_pointer_width = "64")]
        assert_eq!(size_of::<FunctionEntry>(), 32);
        assert!(FunctionMemo::place(usize::MAX) < FUNCTIONS);
        assert!(LookupMemo::place(usize::MAX, usize::MAX) < SETS);
    }

    /// A function is found by its name while no internal function changes.
    #[test]
    fn functions_by_name() {
        let memo = FunctionMemo::default();
        let name = ZStr::intern_permanent(b"app\\strlen".as_slice());
        let record = std::ptr::without_provenance::<InternalFunction>(8);
        assert!(memo.get(&name, 1).is_none());
        memo.put(&name, 1, record, true);
        let e = memo.get(&name, 1).expect("there");
        assert!(e.is_fallback() && std::ptr::eq(e.record(), record));
        assert_eq!(e.tag(), crate::name_map::tag_of(name.hash_value()));
        assert!(memo.get(&name, 2).is_none());
        let counted = ZStr::new(b"app\\a_counted_name".as_slice());
        memo.put(&counted, 1, record, false);
        assert!(memo.get(&counted, 1).is_none());
    }

    /// Answers are found by class and name, the newest for a pair, and a
    /// class's entries keep its memory but not the class.
    #[test]
    fn answers_by_class_and_name() {
        let vm = crate::Vm::new(&crate::VmOptions::default(), Box::new(std::io::sink()));
        let class = |n: &[u8]| vm.classes.get(n).cloned().expect("a builtin class");
        let (a, b) = (class(b"exception"), class(b"error"));
        let long = ZStr::intern_permanent(b"a_method_name_in_a_block".as_slice());
        let short = ZStr::intern_permanent(b"m".as_slice());
        let memo = LookupMemo::default();
        assert!(memo.get(&a, &long).is_none());
        memo.put(&a, &long, 1, ANY_SCOPE);
        memo.put(&b, &long, 2, Rc::as_ptr(&a) as usize | STATIC);
        memo.put(&a, &short, 3, 0);
        let answer = |c: &Rc<Class>, n: &ZStr| memo.get(c, n).map(Entry::answer);
        assert_eq!(answer(&a, &long), Some(1));
        assert_eq!(answer(&b, &long), Some(2));
        assert_eq!(answer(&a, &short), Some(3));
        assert_eq!(answer(&b, &short), None);
        let e = memo.get(&b, &long).expect("there");
        assert!(e.has(STATIC) && !e.has(ANY_SCOPE));
        assert!(std::ptr::eq(e.scope(), Rc::as_ptr(&a)));
        memo.put(&a, &long, 4, 0);
        assert_eq!(answer(&a, &long), Some(4));
        // A counted string's address may be another's later.
        let counted = ZStr::new(b"a_counted_method_name".as_slice());
        memo.put(&a, &counted, 5, 0);
        assert_eq!(answer(&a, &counted), None);
        let weak = Rc::weak_count(&a);
        drop(memo);
        assert_eq!(Rc::weak_count(&a), weak - 2);
    }
}
