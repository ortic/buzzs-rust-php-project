// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! The functions a file declares before it runs, on their way between the
//! file and the function table.
//!
//! php-src copies them from the cached script's own table, bucket by bucket
//! (`zend_accel_function_hash_copy()`), and forgets them the same way
//! (`zend_hash_discard()`), without a look at a function or its name. Here
//! an entry holds its name and its function, and making and dropping one
//! writes their counts: three cold cache lines a function when it is
//! declared and two when the request ends, for the thousands of functions
//! of which a request calls a few hundred. So a request's end hands the
//! entries back to the file, which has them ready for the next request.

use super::CompiledUnit;
use crate::func::Func;
use crate::name_map::Slot;
use crate::Vm;
use std::cell::RefCell;
use std::rc::Rc;

/// The function table's entries of a file's hoisted functions while they
/// are not in the table, the last function's first; none before the end of
/// a request that declared them.
#[derive(Debug, Default)]
pub(crate) struct HoistedFunctions(RefCell<Vec<Slot<Func>>>);

/// A file whose functions are the table's entries `start..end`.
#[derive(Debug)]
pub(crate) struct Declared {
    start: usize,
    end: usize,
    of: Rc<HoistedFunctions>,
}

impl Vm {
    /// Declares the hoisted functions of `unit` whose entries an earlier
    /// request left, up to the first whose name is taken: how many. (An
    /// observer is told of each function: none for it.)
    pub(super) fn declare_functions_again(&mut self, unit: &CompiledUnit) -> usize {
        let Some(of) = unit.brief().functions.as_ref() else {
            return 0;
        };
        if self.observer.enabled {
            return 0;
        }
        let mut entries = of.0.borrow_mut();
        let mut done = 0;
        while let Some(entry) = entries.pop() {
            if self.functions.put_back(entry).is_err() {
                entries.clear();
                break;
            }
            debug_assert!(matches!(
                self.functions.last(),
                Some(Func::User(f)) if crate::func::Fun::ptr_eq(
                    f,
                    &unit.decls.functions.borrow()[unit.hoisted_functions[done] as usize]
                )
            ));
            done += 1;
        }
        done
    }

    /// Notes that the entries from `start` on are the hoisted functions of
    /// `unit`, when they all are.
    pub(super) fn note_declared(&mut self, unit: &CompiledUnit, start: usize) {
        let end = self.functions.len();
        if let Some(of) = unit.brief().functions.as_ref() {
            if end - start == unit.hoisted_functions.len() {
                let of = of.clone();
                // (Its room is no request's memory, as `Written`'s.)
                if self.declared.len() == self.declared.capacity() {
                    php_memlimit::persistent(|| self.declared.reserve(64));
                }
                self.declared.push(Declared { start, end, of });
            }
        }
    }

    /// Takes the request's functions out of the table, all after the first
    /// `clean` that are not internal ones: those of a file back to it.
    pub(crate) fn forget_functions(&mut self, clean: usize) {
        while let Some(Declared { start, end, of }) = self.declared.pop() {
            // The ones declared later, when their statement ran.
            while self.functions.len() > end && self.functions.last().is_some_and(Func::is_user) {
                self.functions.pop();
            }
            // (An internal function came after them.)
            if self.functions.len() != end || start < clean {
                break;
            }
            let mut entries = of.0.borrow_mut();
            entries.clear();
            entries.reserve_exact(end - start);
            for _ in start..end {
                entries.extend(self.functions.pop());
            }
        }
        self.declared.clear();
        self.functions
            .retain_from(clean, |_, f| matches!(f, Func::Builtin(_)));
    }
}
