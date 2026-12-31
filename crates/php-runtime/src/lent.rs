// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! [`Lent`]: handles and copies php-src does not make.

use crate::{PhpRef, ZArray};
use std::fmt;
use std::mem::ManuallyDrop;
use std::ops::Deref;

/// What [`Lent`] can hold.
pub trait ReleaseLent {
    /// Lets go of the handle. No possible root is noted: neither what it is a
    /// handle of, nor what a table it was the last handle of held, others hold
    /// that too.
    fn release_lent(self);
}

/// A handle native code holds where php-src works on what the caller has:
/// the reference of a by-reference parameter, or a table of an object's
/// properties made for one look at them, where php-src looks at the object's
/// own (`zend_get_properties_for`, `Z_OBJPROP_P`).
///
/// It is dropped without noting a possible root (`gc_check_possible_root`):
/// php-src releases nothing there, so its `gc_status()` shows no root, and
/// none can be missing: what is reached from here is held by whom it was
/// taken from as well, whose release notes it.
pub struct Lent<T: ReleaseLent>(ManuallyDrop<T>);

impl<T: ReleaseLent> Lent<T> {
    #[inline]
    #[must_use]
    pub fn new(handle: T) -> Self {
        Lent(ManuallyDrop::new(handle))
    }

    /// The handle, to be kept: its release is one like any other then.
    #[inline]
    #[must_use]
    pub fn into_inner(this: Self) -> T {
        let mut this = ManuallyDrop::new(this);
        // SAFETY: `this` is neither dropped nor used again.
        unsafe { ManuallyDrop::take(&mut this.0) }
    }
}

impl<T: ReleaseLent> Drop for Lent<T> {
    #[inline]
    fn drop(&mut self) {
        // SAFETY: the one place that takes the handle of a value being
        // dropped; it is not used again.
        unsafe { ManuallyDrop::take(&mut self.0) }.release_lent();
    }
}

impl<T: ReleaseLent> Deref for Lent<T> {
    type Target = T;
    #[inline]
    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T: ReleaseLent + fmt::Debug> fmt::Debug for Lent<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        (**self).fmt(f)
    }
}

impl ReleaseLent for ZArray {
    #[inline]
    fn release_lent(self) {
        self.release_last_with::<crate::array::PlainRelease>();
    }
}

impl ReleaseLent for PhpRef {
    #[inline]
    fn release_lent(self) {
        self.release_unnoted();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ref_roots;
    use crate::Value;

    /// The roots noted while `f` runs.
    fn noted(f: impl FnOnce()) -> usize {
        let was = ref_roots::set_recording(true);
        let before = ref_roots::len();
        f();
        let n = ref_roots::len() - before;
        ref_roots::set_recording(was);
        n
    }

    #[test]
    fn lent_handles_note_no_root() {
        let inner = ZArray::from_values([Value::Int(1)]);
        let copy = || ZArray::from_values([Value::Array(inner.clone())]);
        assert_eq!(noted(|| drop(Lent::new(copy()))), 0);
        assert_eq!(inner.refcount(), 1);
        let r = PhpRef::new(Value::Array(copy()));
        assert_eq!(noted(|| drop(Lent::new(r.clone()))), 0);
        assert_eq!(r.refcount(), 1);
        // The same without: the array others hold, then the reference's.
        assert_eq!(noted(|| drop(copy())), 1);
        assert_eq!(noted(|| drop(r.clone())), 1);
    }

    #[test]
    fn a_lent_handle_can_be_kept() {
        let a = ZArray::from_values([Value::Int(1)]);
        let b = Lent::into_inner(Lent::new(a.clone()));
        assert_eq!((a.refcount(), b.len()), (2, 1));
        drop(b);
        assert_eq!(a.refcount(), 1);
    }
}
