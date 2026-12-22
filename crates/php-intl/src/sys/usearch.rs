// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! `usearch_*` — collation-based string search.

use std::sync::Arc;

use crate::error::UErrorCode;
use crate::ffi::{self, len32, UStringSearch};
use crate::sys::ubrk::BreakIterator;

/// `USEARCH_DONE`.
pub const DONE: i32 = -1;

/// The collator of a search.
#[derive(Debug)]
pub struct SearchCollator(*mut ffi::UCollator);

impl SearchCollator {
    /// `ucol_open(locale)`, comparing digits one by one: ICU's string search
    /// does not support numeric collation.
    pub fn open(locale: &str) -> Result<Self, UErrorCode> {
        let l = ffi::cstring(locale);
        let mut st = UErrorCode::ZERO;
        // SAFETY: l is NUL-terminated.
        let coll = Self(unsafe { ffi::ucol_open(l.as_ptr(), &mut st) });
        st.check()?;
        coll.set(7, 16)?; // UCOL_NUMERIC_COLLATION, UCOL_OFF
        Ok(coll)
    }

    fn set(&self, attribute: i32, value: i32) -> Result<(), UErrorCode> {
        let mut st = UErrorCode::ZERO;
        // SAFETY: self.0 is a live collator.
        unsafe { ffi::ucol_setAttribute(self.0, attribute, value, &mut st) };
        st.check()
    }

    /// Makes the search ignore case.
    pub fn set_secondary_strength(&self) -> Result<(), UErrorCode> {
        self.set(5, 1) // UCOL_STRENGTH, UCOL_SECONDARY
    }
}

impl Drop for SearchCollator {
    fn drop(&mut self) {
        // SAFETY: owned handle (or null, which is allowed), closed once.
        unsafe { ffi::ucol_close(self.0) }
    }
}

/// An owned `UStringSearch*` borrowing a break iterator.
#[derive(Debug)]
pub struct StringSearch<'a> {
    s: *mut UStringSearch,
    bi: *mut ffi::UBreakIterator,
    _pattern: Arc<[u16]>,
    _text: Arc<[u16]>,
    /// Closed after the search, which `Drop` closes first.
    _coll: SearchCollator,
    _bi: std::marker::PhantomData<&'a mut BreakIterator>,
}

impl<'a> StringSearch<'a> {
    /// `usearch_openFromCollator()`.
    pub fn open(
        pattern: Arc<[u16]>,
        text: Arc<[u16]>,
        coll: SearchCollator,
        bi: &'a mut BreakIterator,
    ) -> Result<Self, UErrorCode> {
        let mut st = UErrorCode::ZERO;
        // SAFETY: pattern/text/coll are kept alive by self; bi is borrowed for 'a.
        let s = unsafe {
            ffi::usearch_openFromCollator(
                pattern.as_ptr(),
                len32(&pattern),
                text.as_ptr(),
                len32(&text),
                coll.0,
                bi.as_ptr(),
                &mut st,
            )
        };
        if st.is_failure() || s.is_null() {
            if !s.is_null() {
                // SAFETY: closed once.
                unsafe { ffi::usearch_close(s) };
            }
            return Err(if st.is_failure() {
                st
            } else {
                UErrorCode::MEMORY_ALLOCATION_ERROR
            });
        }
        Ok(Self {
            s,
            bi: bi.as_ptr(),
            _pattern: pattern,
            _text: text,
            _coll: coll,
            _bi: std::marker::PhantomData,
        })
    }

    /// `usearch_setOffset()`.
    pub fn set_offset(&mut self, pos: i32) -> Result<(), UErrorCode> {
        let mut st = UErrorCode::ZERO;
        // SAFETY: self.s is live.
        unsafe { ffi::usearch_setOffset(self.s, pos, &mut st) };
        st.check()
    }

    /// `usearch_next()`.
    pub fn next_match(&mut self) -> Result<i32, UErrorCode> {
        let mut st = UErrorCode::ZERO;
        // SAFETY: self.s is live.
        let r = unsafe { ffi::usearch_next(self.s, &mut st) };
        st.check().map(|()| r)
    }

    /// `grapheme_usearch_next_from()`: the next match at or after `from`.
    /// ICU returns one that starts before it when `from` is inside a
    /// contraction; the search then goes on from the following boundaries.
    pub fn next_match_from(&mut self, from: i32) -> Result<i32, UErrorCode> {
        let mut pos = self.next_match()?;
        let mut boundary = from;
        while pos != DONE && pos < from {
            boundary = self.following(boundary);
            if boundary == DONE {
                return Ok(DONE);
            }
            self.set_offset(boundary)?;
            pos = self.next_match()?;
        }
        Ok(pos)
    }

    /// `usearch_last()`.
    pub fn last_match(&mut self) -> Result<i32, UErrorCode> {
        let mut st = UErrorCode::ZERO;
        // SAFETY: self.s is live.
        let r = unsafe { ffi::usearch_last(self.s, &mut st) };
        st.check().map(|()| r)
    }

    /// `ubrk_following()` on the borrowed iterator.
    pub fn following(&mut self, pos: i32) -> i32 {
        // SAFETY: the iterator is borrowed (mutably) for 'a and still live.
        unsafe { ffi::ubrk_following(self.bi, pos) }
    }

    /// `ubrk_isBoundary()` on the borrowed iterator.
    pub fn is_boundary(&mut self, pos: i32) -> bool {
        // SAFETY: as above.
        unsafe { ffi::ubrk_isBoundary(self.bi, pos) != 0 }
    }
}

impl Drop for StringSearch<'_> {
    fn drop(&mut self) {
        // SAFETY: owned handle, closed once.
        unsafe { ffi::usearch_close(self.s) }
    }
}
