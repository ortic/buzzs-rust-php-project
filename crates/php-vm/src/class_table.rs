// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! [`ClassTable`]: the declared classes by lower-case name, and the ones
//! asked for by the name they were declared with.

use crate::class::{Class, NameMap};
use php_runtime::ZStr;
use std::cell::Cell;
use std::ops::Deref;
use std::rc::Rc;

/// Places of [`ClassTable`]'s remembered classes.
const PLACES: usize = 512;

/// `EG(class_table)`: read as the [`NameMap`] it is, changed only through
/// its own methods, so that what is remembered of it stays true.
///
/// php-src remembers the class an interned name resolved to in the string
/// (`CE_CACHE`), and so lower-cases and looks up a name once. Here a class
/// found is remembered by the hash of its name; one found there is the
/// answer when its name is the one asked for, letter by letter. Nothing is
/// remembered of a name written differently, of an alias or of a miss.
#[derive(Default)]
pub struct ClassTable {
    classes: NameMap<Rc<Class>>,
    /// Classes of the table, or null; empty until the first is remembered.
    known: Vec<Cell<*const Class>>,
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
    fn place(&self, name: &ZStr) -> Option<&Cell<*const Class>> {
        // (Never out of range once the places are there.)
        #[allow(clippy::cast_possible_truncation)]
        self.known.get(name.hash_value() as usize % PLACES)
    }

    /// The remembered class declared as `name`, if any: `None` says
    /// nothing about the table.
    #[inline]
    pub(crate) fn known(&self, name: &ZStr) -> Option<&Rc<Class>> {
        let p = self.place(name)?;
        if p.get().is_null() {
            return None;
        }
        // SAFETY: the pointer of an `Rc<Class>` the table holds
        // ([`ClassTable::remember`]): the places are emptied before a class
        // leaves the table. An `Rc` is that pointer.
        let class = unsafe { &*std::ptr::from_ref(p).cast::<Rc<Class>>() };
        (class.name == *name).then_some(class)
    }

    /// Remembers `class`, which the table gave for `name`, when that is the
    /// name it was declared with.
    #[inline]
    pub(crate) fn remember(&self, name: &ZStr, class: &Rc<Class>) {
        if class.name == *name {
            if let Some(p) = self.place(name) {
                // SAFETY: an `Rc` is one pointer, copied without its count.
                p.set(unsafe { std::mem::transmute_copy::<Rc<Class>, *const Class>(class) });
            }
        }
    }

    fn forget(&mut self) {
        for p in &mut self.known {
            *p = Cell::new(std::ptr::null());
        }
    }

    /// Makes room for `additional` more classes.
    pub fn reserve(&mut self, additional: usize) {
        self.classes.reserve(additional);
    }

    /// Declares `class` as `lc`; the class that was there.
    pub fn insert(&mut self, lc: ZStr, class: Rc<Class>) -> Option<Rc<Class>> {
        if self.known.is_empty() {
            // The table is the VM's, not the request's
            // (`memory_get_usage()`).
            php_memlimit::persistent(|| {
                self.known
                    .resize_with(PLACES, || Cell::new(std::ptr::null()));
            });
        }
        let old = self.classes.insert(lc, class);
        if old.is_some() {
            self.forget();
        }
        old
    }

    /// Takes class `lc` out of the table.
    pub fn remove(&mut self, lc: &ZStr) -> Option<Rc<Class>> {
        self.forget();
        self.classes.remove(lc)
    }

    /// Keeps the classes `keep` answers true for.
    pub fn retain(&mut self, keep: impl FnMut(&ZStr, &mut Rc<Class>) -> bool) {
        self.forget();
        self.classes.retain(keep);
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
}
