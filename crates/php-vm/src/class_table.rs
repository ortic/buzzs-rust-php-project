// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! [`ClassTable`]: the declared classes by lower-case name, and the ones
//! asked for by the name they were declared with.

use crate::class::{cflags, Class, NameMap};
use crate::name_map::{tag_of, NameQuery};
use php_runtime::ZStr;
use std::cell::Cell;
use std::ops::Deref;
use std::rc::Rc;

/// Places of [`ClassTable`]'s remembered classes. Two classes of one place
/// take it from each other, and a page of a framework declares several
/// hundred classes: with 512 places most lookups of such a page found
/// their class's place taken.
const PLACES: usize = 2048;

/// Places of the names remembered with no class ([`ClassTable::note_asked`]).
/// Each name can be in two of them, side by side: with one, a name in three
/// of a large site's took the place of another.
const ASKED: usize = 4096;

/// How many kept classes get a number ([`ClassTable::mark_kept`]) in a
/// thread's life: numbers are not used again, so that one never stands for
/// two classes. A server that links more (its files change all day) goes
/// on without.
pub(crate) const KEPT_NUMBERS: u32 = 1 << 16;

/// `EG(class_table)`: read as the [`NameMap`] it is, changed only through
/// its own methods, so that what is remembered of it stays true.
///
/// php-src remembers the class an interned name resolved to in the string
/// (`CE_CACHE`), and so lower-cases and looks up a name once. Here a class
/// is remembered by the hash of its name, from its declaration on; one
/// found there is the answer when its name is the one asked for, letter by
/// letter. Nothing is remembered of a name written differently, of an alias
/// or of a miss.
#[derive(Default)]
pub struct ClassTable {
    classes: NameMap<Rc<Class>>,
    /// The VM's request (`Vm::cache_epoch`), noted in the classes declared
    /// ([`Class::declared_in`]).
    pub(crate) epoch: usize,
    /// Classes of the table, or null; empty until the first is remembered.
    known: Vec<Cell<*const Class>>,
    /// The places of `known` that hold a class, in its first `taken_len`
    /// entries: what [`ClassTable::forget`] empties, instead of every
    /// place at the end of every request.
    taken: Vec<Cell<usize>>,
    taken_len: Cell<usize>,
    /// Whether an internal class (an alias of one) was declared since
    /// [`ClassTable::settle`].
    internal_added: bool,
    /// A bit for each kept class (`classlink`'s links that outlive a
    /// request) by its number: set, the class is in the table under its own
    /// name. Clear says nothing. What a kept link was made with is so
    /// checked in a few words, without looking up a name or at a class.
    kept_here: Vec<u64>,
    /// Names asked for while no class had them, by their hash: the word of
    /// a permanent string that is a valid class name ([`ZStr::identity`])
    /// and the hash of that name in lower case; empty until the first class
    /// is declared. Neither ever changes, so an entry is good for the
    /// table's life, whatever classes come and go: a request that asks for
    /// the class an earlier one asked for, before it is loaded, need not
    /// lower-case, hash and check the name again.
    asked: Vec<Cell<(usize, u64)>>,
}

impl std::fmt::Debug for ClassTable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_set().entries(self.classes.keys()).finish()
    }
}

impl Deref for ClassTable {
    type Target = NameMap<Rc<Class>>;
    #[inline]
    fn deref(&self) -> &NameMap<Rc<Class>> {
        &self.classes
    }
}

impl ClassTable {
    /// The place of a class named `name`.
    #[inline]
    fn place<Q: NameQuery + ?Sized>(&self, name: &Q) -> Option<&Cell<*const Class>> {
        // (Never out of range once the places are there.)
        #[allow(clippy::cast_possible_truncation)]
        self.known.get(name.name_hash() as usize % PLACES)
    }

    /// The remembered class declared as `name`, if any: `None` says
    /// nothing about the table.
    #[inline]
    pub(crate) fn known<Q: NameQuery + ?Sized>(&self, name: &Q) -> Option<&Rc<Class>> {
        let p = self.place(name)?;
        if p.get().is_null() {
            return None;
        }
        // SAFETY: the pointer of an `Rc<Class>` the table holds
        // ([`ClassTable::remember`]): the places are emptied before a class
        // leaves the table. An `Rc` is that pointer.
        let class = unsafe { &*std::ptr::from_ref(p).cast::<Rc<Class>>() };
        name.is_name(&class.name).then_some(class)
    }

    /// Whether `name` is remembered as a valid class name, and no class of
    /// the table has it in any case; `false` says nothing.
    #[inline]
    pub(crate) fn lacks_asked(&self, name: &ZStr) -> bool {
        let word = name.identity().0;
        self.asked_places(name)
            .find(|p| p.get().0 == word)
            .is_some_and(|p| self.classes.lacks(tag_of(p.get().1)))
    }

    /// The two places of `name` among the names asked for: none before the
    /// first class.
    #[inline]
    fn asked_places(&self, name: &ZStr) -> impl Iterator<Item = &Cell<(usize, u64)>> {
        // (Never out of range once the places are there.)
        #[allow(clippy::cast_possible_truncation)]
        let at = name.hash_value() as usize % ASKED;
        self.asked.get(at).into_iter().chain(self.asked.get(at ^ 1))
    }

    /// Forgets the names of [`ClassTable::note_asked`].
    pub(crate) fn forget_asked(&self) {
        for place in &self.asked {
            place.set((0, 0));
        }
    }

    /// Remembers `name`, a permanent string, a valid class name without a
    /// leading backslash, with the hash of its lower case.
    pub(crate) fn note_asked(&self, name: &ZStr, lc_hash: u64) {
        debug_assert!(name.is_permanent());
        let word = name.identity().0;
        let place = self
            .asked_places(name)
            .find(|p| matches!(p.get().0, w if w == word || w == 0))
            .or_else(|| self.asked_places(name).next());
        if let Some(place) = place {
            place.set((word, lc_hash));
        }
    }

    /// Remembers `class`, which the table gave for `name`, when that is the
    /// name it was declared with.
    #[inline]
    pub(crate) fn remember(&self, name: &ZStr, class: &Rc<Class>) {
        if class.name == *name {
            self.remember_at(name.hash_value(), class);
        }
    }

    /// [`ClassTable::remember`] of a class whose name has the hash `hash`.
    #[inline]
    fn remember_at(&self, hash: u64, class: &Rc<Class>) {
        // (Never out of range once the places are there.)
        #[allow(clippy::cast_possible_truncation)]
        let at = hash as usize % PLACES;
        let Some(p) = self.known.get(at) else {
            return;
        };
        if p.get().is_null() {
            // A place taken is listed for `forget`: there is room for
            // every place, and one that could not be listed stays empty.
            let n = self.taken_len.get();
            let Some(t) = self.taken.get(n) else {
                return;
            };
            t.set(at);
            self.taken_len.set(n + 1);
        }
        // SAFETY: an `Rc` is one pointer, copied without its count.
        p.set(unsafe { std::mem::transmute_copy::<Rc<Class>, *const Class>(class) });
    }

    /// Notes that the kept class numbered `number` is in the table under
    /// its own lower-case name, which the caller has just seen to.
    pub(crate) fn mark_kept(&mut self, number: u32) {
        if number >= KEPT_NUMBERS {
            return;
        }
        let word = number as usize / 64;
        if word >= self.kept_here.len() {
            // (The VM's, as the places above; perhaps while a script's class is
            // linked.)
            php_memlimit::lasting(|| {
                php_memlimit::persistent(|| self.kept_here.resize(word + 1, 0));
            });
        }
        self.kept_here[word] |= 1_u64 << (number % 64);
    }

    /// Whether all the kept classes of these numbers are known to be in the
    /// table ([`ClassTable::mark_kept`]).
    #[inline]
    pub(crate) fn all_kept_here(&self, mut numbers: impl Iterator<Item = u32>) -> bool {
        numbers.all(|n| {
            self.kept_here
                .get(n as usize / 64)
                .is_some_and(|w| (*w >> (n % 64)) & 1 != 0)
        })
    }

    /// [`ClassTable::insert`] of the kept class numbered `number` under its
    /// own name `lc`, given the hashes of that and of its declared name;
    /// `false`, and nothing changed, when the name is taken. Neither string
    /// is read, nor the class.
    pub(crate) fn insert_kept(
        &mut self,
        lc: &ZStr,
        lc_hash: u64,
        name_hash: u64,
        class: &Rc<Class>,
        number: u32,
    ) -> bool {
        // (The places are there from the first class on, an internal one.)
        if self.known.is_empty() || !self.classes.insert_vacant(lc, lc_hash, class.clone()) {
            return false;
        }
        self.remember_at(name_hash, class);
        self.mark_kept(number);
        // (On the line the count is on.)
        class.declared_in.set(self.epoch);
        true
    }

    /// Empties the places that hold a class, and the marks of the kept
    /// ones: some class leaves the table.
    fn forget(&mut self) {
        self.kept_here.fill(0);
        let n = self.taken_len.replace(0);
        for t in self.taken.iter().take(n) {
            if let Some(p) = self.known.get(t.get()) {
                p.set(std::ptr::null());
            }
        }
    }

    /// Makes room for `additional` more classes.
    pub fn reserve(&mut self, additional: usize) {
        self.classes.reserve(additional);
    }

    /// Declares `class` as `lc`; the class that was there. A class declared
    /// under its own name is remembered for it at once: the first lookup by
    /// that name finds it without lower-casing the name.
    pub fn insert(&mut self, lc: ZStr, class: Rc<Class>) -> Option<Rc<Class>> {
        if self.known.is_empty() {
            // The table is the VM's, not the request's
            // (`memory_get_usage()`).
            php_memlimit::persistent(|| {
                self.known
                    .resize_with(PLACES, || Cell::new(std::ptr::null()));
                self.taken.resize_with(PLACES, || Cell::new(0));
                self.asked.resize_with(ASKED, || Cell::new((0, 0)));
            });
        }
        if class.flags & cflags::INTERNAL != 0 {
            self.internal_added = true;
        }
        // (An alias is declared under another name than its class's; a
        // class's `lc_name` is its name in lower case.)
        let own = (class.lc_name == lc).then(|| class.clone());
        let old = self.classes.insert(lc, class);
        if let Some(old) = &old {
            old.declared_in.set(0);
            self.forget();
        }
        if let Some(class) = own {
            class.declared_in.set(self.epoch);
            self.remember(&class.name, &class);
        }
        old
    }

    /// Whether an internal class or an alias of one was declared since
    /// [`ClassTable::settle`]: without one, every class declared since is a
    /// user class, and the end of a request need not look at them.
    pub(crate) fn internal_added(&self) -> bool {
        self.internal_added
    }

    /// The table holds what it has at the start of a request.
    pub(crate) fn settle(&mut self) {
        self.internal_added = false;
    }

    /// Takes class `lc` out of the table.
    pub fn remove(&mut self, lc: &ZStr) -> Option<Rc<Class>> {
        self.forget();
        let gone = self.classes.remove(lc);
        if let Some(c) = &gone {
            c.declared_in.set(0);
        }
        gone
    }

    /// Keeps the first `first` classes, and of the ones declared after them
    /// those `keep` answers true for ([`NameMap::retain_from`]).
    pub fn retain_from(&mut self, first: usize, keep: impl FnMut(&ZStr, &mut Rc<Class>) -> bool) {
        self.forget();
        self.classes.retain_from(first, keep);
    }

    /// Drops the classes after the first `first`, the last one first.
    pub(crate) fn discard_after(&mut self, first: usize) {
        self.forget();
        self.classes.discard_after(first);
    }
}

#[cfg(test)]
mod tests {
    use crate::{Vm, VmOptions};
    use php_runtime::ZStr;

    /// A class found by name is the table's class of that name, after
    /// aliases, removals and replacements, in any case.
    #[test]
    fn remembered_classes_follow_the_table() {
        let mut vm = Vm::new(&VmOptions::default(), Box::new(std::io::sink()));
        vm.run_script(b"<?php class Ab {} class_alias('Ab', 'Cd');", "t.php");
        let (ab, lc) = (ZStr::from("Ab"), ZStr::from("ab"));
        let class = vm.find_class_named(&ab).expect("declared");
        assert!(std::rc::Rc::ptr_eq(
            vm.classes.known(&ab).expect("known"),
            &class
        ));
        for other in ["AB", "ab", "\\Ab", "Cd"] {
            let name = ZStr::from(other);
            let found = vm.find_class_named(&name).expect("declared");
            assert!(std::rc::Rc::ptr_eq(&found, &class));
            assert!(vm.classes.known(&name).is_none(), "{other}");
        }
        let std_class = vm.find_class(b"stdClass").expect("internal");
        vm.classes.insert(lc.clone(), std_class.clone());
        let found = vm.find_class_named(&ab).expect("replaced");
        assert!(std::rc::Rc::ptr_eq(&found, &std_class));
        assert!(vm.classes.known(&ab).is_none());
        vm.classes.insert(lc.clone(), class);
        assert!(vm.find_class_named(&ab).is_some() && vm.classes.known(&ab).is_some());
        vm.classes.remove(&lc);
        assert!(vm.find_class_named(&ab).is_none());
        assert!(vm.find_class_named(&ZStr::from("Missing")).is_none());
    }

    /// A class is known by its name from its declaration on, before any
    /// lookup; an alias and another spelling are not, nor is a class the
    /// table gave up. As many classes as the table has places stay right.
    #[test]
    fn a_declared_class_is_known_before_it_is_looked_up() {
        use std::fmt::Write as _;
        let mut vm = Vm::new(&VmOptions::default(), Box::new(std::io::sink()));
        let mut src = String::from("<?php class Ef {} class_alias('Ef', 'Gh');");
        for i in 0..3000 {
            let _ = write!(src, " class K{i} {{}}");
        }
        vm.run_script(src.as_bytes(), "t.php");
        let ef = ZStr::from("Ef");
        let class = vm.find_class(b"ef").expect("declared");
        // (`find_class` remembers nothing: the place, if still Ef's, is
        // from the declaration.)
        if let Some(known) = vm.classes.known(&ef) {
            assert!(std::rc::Rc::ptr_eq(known, &class));
        }
        let mut known = 0;
        for i in 0..3000 {
            let name = ZStr::from(format!("K{i}").as_str());
            let declared = vm.find_class(name.as_bytes()).expect("declared");
            if let Some(c) = vm.classes.known(&name) {
                assert!(std::rc::Rc::ptr_eq(c, &declared), "K{i}");
                known += 1;
            }
            let found = vm.find_class_named(&name).expect("declared");
            assert!(std::rc::Rc::ptr_eq(&found, &declared), "K{i}");
        }
        // (The last one declared has its place for certain.)
        assert!(known > 0 && vm.classes.known(&ZStr::from("K2999")).is_some());
        for other in ["EF", "ef", "Gh"] {
            assert!(vm.classes.known(&ZStr::from(other)).is_none(), "{other}");
        }
        vm.classes.remove(&ZStr::from("ef"));
        assert!(vm.classes.known(&ef).is_none());
        // (Every place was emptied, and is taken again by a lookup.)
        for i in 0..3000 {
            let name = ZStr::from(format!("K{i}").as_str());
            assert!(vm.classes.known(&name).is_none(), "K{i}");
        }
        for i in [0, 2999] {
            let name = ZStr::from(format!("K{i}").as_str());
            let found = vm.find_class_named(&name).expect("declared");
            assert!(std::rc::Rc::ptr_eq(
                vm.classes.known(&name).expect("known"),
                &found
            ));
        }
        vm.classes.remove(&ZStr::from("k0"));
        assert!(vm.classes.known(&ZStr::from("K2999")).is_none());
    }

    /// A name asked for with no class is known to have none until a class
    /// gets it, in whatever case or as an alias, and again once it is gone.
    /// Only a permanent string of a valid name is remembered.
    #[test]
    fn a_name_without_a_class_is_remembered_until_a_class_has_it() {
        let mut vm = Vm::new(&VmOptions::default(), Box::new(std::io::sink()));
        vm.run_script(b"<?php class Mn {}", "t.php");
        // (Short names are in the handle's word: permanent.)
        let (op, lc) = (ZStr::from("Op"), ZStr::from("op"));
        assert!(op.is_permanent());
        assert!(!vm.classes.lacks_asked(&op));
        assert!(vm.find_class_named(&op).is_none());
        assert!(vm.classes.lacks_asked(&op));
        assert!(vm.find_class_named(&op).is_none());
        let class = vm.find_class(b"mn").expect("declared");
        vm.classes.insert(lc.clone(), class.clone());
        assert!(!vm.classes.lacks_asked(&op));
        let found = vm.find_class_named(&op).expect("an alias");
        assert!(std::rc::Rc::ptr_eq(&found, &class));
        vm.classes.remove(&lc);
        assert!(vm.classes.lacks_asked(&op));
        assert!(vm.find_class_named(&op).is_none());
        for other in ["\\Qr", "a-b", ""] {
            let name = ZStr::from(other);
            assert!(vm.find_class_named(&name).is_none());
            assert!(!vm.classes.lacks_asked(&name), "{other}");
        }
    }

    /// A kept class's mark says that it is in the table; it goes when any
    /// class leaves.
    #[test]
    fn the_marks_of_kept_classes_go_when_a_class_leaves() {
        let mut vm = Vm::new(&VmOptions::default(), Box::new(std::io::sink()));
        vm.run_script(b"<?php class Ij {} class Kl {}", "t.php");
        let (ij, lc) = (ZStr::from("Ij"), ZStr::from("ij"));
        let class = vm.find_class_named(&ij).expect("declared");
        let put = |vm: &mut Vm| {
            vm.classes
                .insert_kept(&lc, lc.hash_value(), ij.hash_value(), &class, 70)
        };
        // (The name is taken.)
        assert!(!put(&mut vm));
        assert!(!vm.classes.all_kept_here([70].into_iter()));
        vm.classes.remove(&lc);
        assert!(put(&mut vm));
        assert!(vm.classes.all_kept_here([70].into_iter()));
        assert!(!vm.classes.all_kept_here([70, 3].into_iter()));
        assert!(std::rc::Rc::ptr_eq(
            vm.classes.known(&ij).expect("known"),
            &class
        ));
        let found = vm.find_class(b"ij").expect("declared");
        assert!(std::rc::Rc::ptr_eq(&found, &class));
        vm.classes.remove(&ZStr::from("kl"));
        assert!(!vm.classes.all_kept_here([70].into_iter()));
    }
}
