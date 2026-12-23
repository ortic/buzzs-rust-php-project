// Derived from php-src Zend/zend_execute.h, Zend/zend_execute.c, Zend/zend_compile.h. Similarity metric to original: 7%
//   Copyright © Zend Technologies Ltd., a subsidiary company of Perforce Software, Inc., and Contributors.
//   Authors: Andi Gutmans <andi@php.net>, Zeev Suraski <zeev@php.net>, Dmitry Stogov <dmitry@php.net>
// Rust port: Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// SPDX-License-Identifier: BSD-3-Clause

//! The call frame header and the VM stack, exactly as php-src lays them
//! out (`struct _zend_execute_data`, `struct _zend_vm_stack`): a call is
//! one block on a paged stack, the 80-byte header followed by the compiled
//! variables and the temporaries as 16-byte values at fixed offsets from
//! the frame (`ZEND_CALL_VAR_NUM`); a call bumps the stack's top, a return
//! lowers it (`zend_vm_stack_push_call_frame`,
//! `zend_vm_stack_free_call_frame`).

// The VM stack's push and free are `zend_always_inline` in C, as are the
// header's accessors; its pages are bytes cut into 16-byte slots (every
// pointer into them is a slot's, 16-byte aligned), and every offset taken
// between two of them is forward.
#![allow(
    clippy::inline_always,
    clippy::cast_ptr_alignment,
    clippy::cast_sign_loss
)]

use php_runtime::Value;
use std::alloc::{self, Layout};
use std::ptr;

/// `zval` as the header holds it: the 16 bytes of a [`Value`] that the
/// header does not own (`EX(This)` holds an object only with
/// `ZEND_CALL_RELEASE_THIS`, and its type info carries the call flags).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct RawZval {
    /// `value`: the object or the called class (`Z_PTR(EX(This))`).
    pub word: u64,
    /// `u1.type_info`: the type byte (`IS_OBJECT` or `IS_UNDEF`), its
    /// flags, and in the top 16 bits the call info (`ZEND_CALL_INFO`).
    pub type_info: u32,
    /// `u2.num_args` (`ZEND_CALL_NUM_ARGS`).
    pub num_args: u32,
}

/// `struct _zend_execute_data`: a call frame's header.
#[repr(C)]
#[derive(Debug)]
pub struct ExecuteData {
    /// `opline`: the executing instruction.
    pub opline: *const u8,
    /// `call`: the call being prepared (`INIT_*` .. `DO_*CALL`).
    pub call: *mut ExecuteData,
    /// `return_value`: where the return value goes, or null.
    pub return_value: *mut Value,
    /// `func`: the executing function.
    pub func: *const u8,
    /// `This`: `$this` or the called class, the call info and `num_args`.
    pub this: RawZval,
    /// `prev_execute_data`: the caller.
    pub prev_execute_data: *mut ExecuteData,
    /// `symbol_table`: the attached symbol table, or null.
    pub symbol_table: *mut u8,
    /// `run_time_cache`: the function's run-time cache.
    pub run_time_cache: *mut *mut u8,
    /// `extra_named_params`: named arguments collected by a variadic.
    pub extra_named_params: *mut u8,
}

#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(size_of::<ExecuteData>() == 80);
    assert!(std::mem::offset_of!(ExecuteData, opline) == 0);
    assert!(std::mem::offset_of!(ExecuteData, call) == 8);
    assert!(std::mem::offset_of!(ExecuteData, return_value) == 16);
    assert!(std::mem::offset_of!(ExecuteData, func) == 24);
    assert!(std::mem::offset_of!(ExecuteData, this) == 32);
    assert!(std::mem::offset_of!(ExecuteData, prev_execute_data) == 48);
    assert!(std::mem::offset_of!(ExecuteData, symbol_table) == 56);
    assert!(std::mem::offset_of!(ExecuteData, run_time_cache) == 64);
    assert!(std::mem::offset_of!(ExecuteData, extra_named_params) == 72);
    assert!(size_of::<RawZval>() == size_of::<Value>());
};

/// `ZEND_CALL_FRAME_SLOT`: the header's size in 16-byte slots.
pub const CALL_FRAME_SLOT: usize = size_of::<ExecuteData>().div_ceil(size_of::<Value>());

/// The `ZEND_CALL_*` flags of `ZEND_CALL_INFO` (the top 16 bits of
/// `Z_TYPE_INFO(EX(This))`).
pub mod call_info {
    /// `ZEND_CALL_FUNCTION`
    pub const FUNCTION: u32 = 0;
    /// `ZEND_CALL_CODE`
    pub const CODE: u32 = 1 << 16;
    /// `ZEND_CALL_NESTED`
    pub const NESTED: u32 = 0;
    /// `ZEND_CALL_TOP`
    pub const TOP: u32 = 1 << 17;
    /// `ZEND_CALL_ALLOCATED`
    pub const ALLOCATED: u32 = 1 << 18;
    /// `ZEND_CALL_FREE_EXTRA_ARGS`
    pub const FREE_EXTRA_ARGS: u32 = 1 << 19;
    /// `ZEND_CALL_HAS_SYMBOL_TABLE`
    pub const HAS_SYMBOL_TABLE: u32 = 1 << 20;
    /// `ZEND_CALL_RELEASE_THIS`
    pub const RELEASE_THIS: u32 = 1 << 21;
    /// `ZEND_CALL_CLOSURE`
    pub const CLOSURE: u32 = 1 << 22;
    /// `ZEND_CALL_FAKE_CLOSURE`
    pub const FAKE_CLOSURE: u32 = 1 << 23;
    /// `ZEND_CALL_GENERATOR`
    pub const GENERATOR: u32 = 1 << 24;
    /// `ZEND_CALL_DYNAMIC`
    pub const DYNAMIC: u32 = 1 << 25;
    /// `ZEND_CALL_MAY_HAVE_UNDEF`
    pub const MAY_HAVE_UNDEF: u32 = 1 << 26;
    /// `ZEND_CALL_HAS_EXTRA_NAMED_PARAMS`
    pub const HAS_EXTRA_NAMED_PARAMS: u32 = 1 << 27;
    /// `ZEND_CALL_OBSERVED`
    pub const OBSERVED: u32 = 1 << 28;
    /// `ZEND_CALL_JIT_RESERVED`
    pub const JIT_RESERVED: u32 = 1 << 29;
    /// On the frame of an internal constructor `new` calls: an object whose
    /// constructor fails is never destructed
    /// (`zend_object_store_ctor_failed`). (There is no JIT frame here.)
    pub const NEW_CTOR: u32 = JIT_RESERVED;
    /// `ZEND_CALL_NEEDS_REATTACH`
    pub const NEEDS_REATTACH: u32 = 1 << 30;
    /// `ZEND_CALL_SEND_ARG_BY_REF`
    pub const SEND_ARG_BY_REF: u32 = 1 << 31;
    /// `ZEND_CALL_HAS_THIS` (`IS_OBJECT_EX`): the type info of an object
    /// `This`.
    pub const HAS_THIS: u32 = php_runtime::value::IS_OBJECT_EX;
}

impl ExecuteData {
    /// `ZEND_CALL_INFO(call)`.
    #[inline(always)]
    #[must_use]
    pub fn call_info(&self) -> u32 {
        self.this.type_info
    }

    /// `ZEND_ADD_CALL_FLAG(call, flag)`.
    #[inline(always)]
    pub fn add_call_flag(&mut self, flag: u32) {
        self.this.type_info |= flag;
    }

    /// `ZEND_DEL_CALL_FLAG(call, flag)`.
    #[inline(always)]
    pub fn del_call_flag(&mut self, flag: u32) {
        self.this.type_info &= !flag;
    }

    /// `ZEND_CALL_KIND(call)`: `ZEND_CALL_CODE | ZEND_CALL_TOP` bits.
    #[inline(always)]
    #[must_use]
    pub fn call_kind(&self) -> u32 {
        self.call_info() & (call_info::CODE | call_info::TOP)
    }

    /// `ZEND_CALL_NUM_ARGS(call)`.
    #[inline(always)]
    #[must_use]
    pub fn num_args(&self) -> u32 {
        self.this.num_args
    }

    /// `ZEND_CALL_NUM_ARGS(call) = n`.
    #[inline(always)]
    pub fn set_num_args(&mut self, n: u32) {
        self.this.num_args = n;
    }

    /// `ZEND_CALL_VAR_NUM(call, n)`: the `n`th 16-byte slot after the
    /// header (compiled variables first, then the temporaries, then the
    /// extra arguments).
    ///
    /// # Safety
    ///
    /// `this` is a frame whose block has at least `n + 1` slots after the
    /// header.
    #[inline(always)]
    #[must_use]
    pub unsafe fn var_num(this: *mut ExecuteData, n: usize) -> *mut Value {
        // SAFETY: the caller's: the slot is inside the frame's block.
        unsafe { this.cast::<Value>().add(CALL_FRAME_SLOT + n) }
    }

    /// `ZEND_CALL_ARG(call, n)`: the `n`th argument (from 1).
    ///
    /// # Safety
    ///
    /// As [`var_num`](Self::var_num), for `n - 1`.
    #[inline(always)]
    #[must_use]
    pub unsafe fn arg(this: *mut ExecuteData, n: usize) -> *mut Value {
        // SAFETY: the caller's.
        unsafe { Self::var_num(this, n - 1) }
    }

    /// `zend_vm_init_call_frame`: the header fields a pushed call sets.
    #[inline(always)]
    pub fn init_call_frame(
        &mut self,
        info: u32,
        func: *const u8,
        num_args: u32,
        object_or_called_scope: u64,
    ) {
        self.func = func;
        self.this.word = object_or_called_scope;
        self.this.type_info = info;
        self.this.num_args = num_args;
    }
}

/// `struct _zend_vm_stack`: one page's header.
#[repr(C)]
#[derive(Debug)]
struct Page {
    top: *mut Value,
    end: *mut Value,
    prev: *mut Page,
}

// `struct _zend_vm_stack` as `scripts/c_layout.c` measures it on x86-64:
// 24 bytes, `top` at 0, `end` at 8, `prev` at 16.
#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(size_of::<Page>() == 24);
    assert!(std::mem::offset_of!(Page, top) == 0);
    assert!(std::mem::offset_of!(Page, end) == 8);
    assert!(std::mem::offset_of!(Page, prev) == 16);
};

/// `ZEND_VM_STACK_HEADER_SLOTS`: a page header's size in 16-byte slots.
const HEADER_SLOTS: usize = size_of::<Page>().div_ceil(size_of::<Value>());
/// `ZEND_VM_STACK_PAGE_SLOTS`.
pub const PAGE_SLOTS: usize = 16 * 1024;
/// `ZEND_VM_STACK_PAGE_SIZE`.
pub const PAGE_SIZE: usize = PAGE_SLOTS * size_of::<Value>();
/// `ZEND_FIBER_VM_STACK_SIZE`.
pub const FIBER_PAGE_SIZE: usize = 1024 * size_of::<Value>();
/// How many freed pages of each size are kept for reuse
/// (`EG(vm_stack_page_cache_count) < 32`).
const PAGE_CACHE_MAX: usize = 32;

/// `ZEND_VM_STACK_PAGE_ALIGNED_SIZE(size, page_size)`.
const fn page_aligned_size(size: usize, page_size: usize) -> usize {
    (size + HEADER_SLOTS * size_of::<Value>() + (page_size - 1)) & !(page_size - 1)
}

fn page_layout(size: usize) -> Layout {
    // A page is a run of 16-byte slots, aligned as a value.
    Layout::from_size_align(size, align_of::<Value>()).expect("a VM stack page's size")
}

/// The VM stack: `EG(vm_stack)`, `EG(vm_stack_top)`, `EG(vm_stack_end)`
/// and the page caches (`EG(vm_stack_page_cache)`,
/// `EG(fiber_vm_stack_page_cache)`).
#[derive(Debug)]
pub struct VmStack {
    /// `EG(vm_stack)`: the current page.
    page: *mut Page,
    /// `EG(vm_stack_top)`.
    top: *mut Value,
    /// `EG(vm_stack_end)`.
    end: *mut Value,
    /// `EG(vm_stack_page_size)`.
    page_size: usize,
    /// Freed pages of `page_size` bytes, linked through `prev`.
    cache: *mut Page,
    cache_count: usize,
    /// Freed fiber pages ([`FIBER_PAGE_SIZE`] bytes).
    fiber_cache: *mut Page,
    fiber_cache_count: usize,
}

impl VmStack {
    /// `zend_vm_stack_init`: one page of [`PAGE_SIZE`].
    #[must_use]
    pub fn new() -> VmStack {
        VmStack::with_page_size(PAGE_SIZE)
    }

    /// `zend_vm_stack_init_ex(page_size)` (a fiber's stack is
    /// [`FIBER_PAGE_SIZE`]).
    #[must_use]
    pub fn with_page_size(page_size: usize) -> VmStack {
        let mut s = VmStack {
            page: ptr::null_mut(),
            top: ptr::null_mut(),
            end: ptr::null_mut(),
            page_size,
            cache: ptr::null_mut(),
            cache_count: 0,
            fiber_cache: ptr::null_mut(),
            fiber_cache_count: 0,
        };
        let page = s.new_page(page_size, ptr::null_mut());
        s.page = page;
        // SAFETY: `page` is a live page this stack just made.
        unsafe {
            s.top = (*page).top;
            s.end = (*page).end;
        }
        s
    }

    /// `zend_vm_stack_cached_page`.
    fn cached_page(&mut self, size: usize) -> *mut Page {
        // SAFETY: the caches hold live pages of their sizes.
        unsafe {
            if size == FIBER_PAGE_SIZE && self.page_size != FIBER_PAGE_SIZE {
                let page = self.fiber_cache;
                if !page.is_null() {
                    self.fiber_cache = (*page).prev;
                    self.fiber_cache_count -= 1;
                }
                return page;
            }
            let page = self.cache;
            if !page.is_null()
                && (*page).end.cast::<u8>().offset_from(page.cast::<u8>()) as usize == size
            {
                self.cache = (*page).prev;
                self.cache_count -= 1;
                return page;
            }
        }
        ptr::null_mut()
    }

    /// `zend_vm_stack_new_page`: a page of `size` bytes after `prev`.
    fn new_page(&mut self, size: usize, prev: *mut Page) -> *mut Page {
        let mut page = self.cached_page(size);
        if page.is_null() {
            // SAFETY: a non-zero size.
            page = unsafe { alloc::alloc(page_layout(size)) }.cast::<Page>();
            if page.is_null() {
                alloc::handle_alloc_error(page_layout(size));
            }
        }
        // SAFETY: `page` is `size` bytes, the header first.
        unsafe {
            let base = page.cast::<Value>();
            ptr::write(
                page,
                Page {
                    top: base.add(HEADER_SLOTS),
                    end: page.cast::<u8>().add(size).cast::<Value>(),
                    prev,
                },
            );
        }
        page
    }

    /// `EG(vm_stack_top)`.
    #[inline(always)]
    #[must_use]
    pub fn top(&self) -> *mut Value {
        self.top
    }

    /// `zend_vm_stack_extend(size)`: a new page holding `size` bytes at its
    /// start, which become the top's.
    fn extend(&mut self, size: usize) -> *mut u8 {
        // SAFETY: `self.page` is the live current page.
        unsafe {
            (*self.page).top = self.top;
        }
        let header = HEADER_SLOTS * size_of::<Value>();
        let page_size = if size < self.page_size - header {
            self.page_size
        } else {
            page_aligned_size(size, self.page_size)
        };
        let page = self.new_page(page_size, self.page);
        self.page = page;
        // SAFETY: the new page holds `size` bytes after its header.
        unsafe {
            let p = (*page).top;
            self.top = p.cast::<u8>().add(size).cast::<Value>();
            self.end = (*page).end;
            p.cast::<u8>()
        }
    }

    /// `zend_vm_stack_push_call_frame_ex`: a frame of `used_slots` 16-byte
    /// slots (the header's included), its header initialised
    /// (`zend_vm_init_call_frame`); a frame that needed a new page has
    /// `ZEND_CALL_ALLOCATED`.
    #[inline(always)]
    pub fn push_call_frame(
        &mut self,
        used_slots: usize,
        info: u32,
        func: *const u8,
        num_args: u32,
        object_or_called_scope: u64,
    ) -> *mut ExecuteData {
        self.push_call_frame_bytes(
            used_slots * size_of::<Value>(),
            info,
            func,
            num_args,
            object_or_called_scope,
        )
    }

    /// [`VmStack::push_call_frame`] of a frame `used` bytes long (C's
    /// `used_stack`, as `ZEND_INIT_FCALL`'s `op1.num` holds it).
    #[inline(always)]
    pub fn push_call_frame_bytes(
        &mut self,
        used: usize,
        info: u32,
        func: *const u8,
        num_args: u32,
        object_or_called_scope: u64,
    ) -> *mut ExecuteData {
        let call = self.top.cast::<ExecuteData>();
        // SAFETY: `top` and `end` bound the current page's free slots.
        let room = unsafe { self.end.cast::<u8>().offset_from(call.cast::<u8>()) } as usize;
        if used > room {
            std::hint::cold_path();
            let call = self.extend(used).cast::<ExecuteData>();
            // SAFETY: the new page holds the frame.
            unsafe {
                (*call).init_call_frame(
                    info | call_info::ALLOCATED,
                    func,
                    num_args,
                    object_or_called_scope,
                );
            }
            return call;
        }
        // SAFETY: the frame fits below `end`.
        unsafe {
            self.top = call.cast::<u8>().add(used).cast::<Value>();
            (*call).init_call_frame(info, func, num_args, object_or_called_scope);
        }
        call
    }

    /// [`VmStack::push_call_frame_bytes`] when [`VmStack::has_room`] said
    /// the frame fits.
    ///
    /// # Safety
    /// `used` bytes fit in the current page.
    #[inline(always)]
    pub unsafe fn push_call_frame_in_room(
        &mut self,
        used: usize,
        info: u32,
        func: *const u8,
        num_args: u32,
        object_or_called_scope: u64,
    ) -> *mut ExecuteData {
        let call = self.top.cast::<ExecuteData>();
        // SAFETY: the caller's.
        unsafe {
            self.top = call.cast::<u8>().add(used).cast::<Value>();
            (*call).init_call_frame(info, func, num_args, object_or_called_scope);
        }
        call
    }

    /// `zend_vm_stack_extend_call_frame`: the top frame `call` grown by
    /// `additional` argument slots (a named argument past those passed);
    /// moved to a new page (`zend_vm_stack_copy_call_frame`: its header
    /// and `passed` arguments copied, `ZEND_CALL_ALLOCATED`, the old page
    /// freed when that leaves it empty) when they do not fit. The frame.
    ///
    /// # Safety
    /// `call` is the top frame of this stack, `passed` its arguments.
    pub unsafe fn extend_call_frame(
        &mut self,
        call: *mut ExecuteData,
        passed: u32,
        additional: u32,
    ) -> *mut ExecuteData {
        // SAFETY: the caller's; `top` and `end` bound the current page.
        unsafe {
            let free = self.end.offset_from(self.top) as usize;
            if free > additional as usize {
                self.top = self.top.add(additional as usize);
                return call;
            }
            std::hint::cold_path();
            let used = self.top.offset_from(call.cast::<Value>()) as usize + additional as usize;
            let new_call = self.extend(used * size_of::<Value>()).cast::<ExecuteData>();
            ptr::copy_nonoverlapping(call, new_call, 1);
            (*new_call).add_call_flag(call_info::ALLOCATED);
            if passed != 0 {
                ptr::copy_nonoverlapping(
                    ExecuteData::var_num(call, 0),
                    ExecuteData::var_num(new_call, 0),
                    passed as usize,
                );
            }
            // The frame leaves the previous page.
            let prev = (*self.page).prev;
            (*prev).top = call.cast::<Value>();
            if (*prev).top == prev.cast::<Value>().add(HEADER_SLOTS) && !(*prev).prev.is_null() {
                (*self.page).prev = (*prev).prev;
                let size = (*prev).end.cast::<u8>().offset_from(prev.cast::<u8>()) as usize;
                alloc::dealloc(prev.cast::<u8>(), page_layout(size));
            }
            new_call
        }
    }

    /// [`VmStack::free_call_frame`] of a frame not `ZEND_CALL_ALLOCATED`.
    ///
    /// # Safety
    /// `call` is the topmost frame of the current page.
    #[inline(always)]
    pub unsafe fn set_top(&mut self, call: *mut ExecuteData) {
        // `EG(vm_stack_top) = (zval*)execute_data`: a frame of the current
        // page (`ZEND_CALL_ALLOCATED` clear) freed.
        self.top = call.cast::<Value>();
    }

    /// Whether `used` bytes fit in the current page (`zend_vm_stack_push_call_frame_ex`'s test).
    #[inline(always)]
    #[must_use]
    pub fn has_room(&self, used: usize) -> bool {
        // SAFETY: `top` and `end` bound the current page's free slots.
        used <= unsafe { self.end.cast::<u8>().offset_from(self.top.cast::<u8>()) } as usize
    }

    /// `zend_vm_stack_free_call_frame_ex`: the top frame `call` goes; a
    /// frame that had a page of its own takes the page with it (kept in
    /// the cache for reuse).
    ///
    /// # Safety
    ///
    /// `call` is the top frame of this stack, pushed by
    /// [`push_call_frame`](Self::push_call_frame).
    #[inline(always)]
    pub unsafe fn free_call_frame(&mut self, call: *mut ExecuteData) {
        // SAFETY: the caller's.
        let info = unsafe { (*call).call_info() };
        if info & call_info::ALLOCATED != 0 {
            std::hint::cold_path();
            self.free_page();
        } else {
            self.top = call.cast::<Value>();
        }
    }

    /// The current page goes back to its predecessor (the allocated
    /// frame's branch of `zend_vm_stack_free_call_frame_ex`).
    #[inline(never)]
    fn free_page(&mut self) {
        let p = self.page;
        // SAFETY: an allocated frame's page has a predecessor.
        unsafe {
            let prev = (*p).prev;
            self.top = (*prev).top;
            self.end = (*prev).end;
            self.page = prev;
            let size = (*p).end.cast::<u8>().offset_from(p.cast::<u8>()) as usize;
            if size == FIBER_PAGE_SIZE && self.page_size != FIBER_PAGE_SIZE {
                if self.fiber_cache_count < PAGE_CACHE_MAX {
                    (*p).prev = self.fiber_cache;
                    self.fiber_cache = p;
                    self.fiber_cache_count += 1;
                    return;
                }
            } else if self.cache_count < PAGE_CACHE_MAX && size == self.page_size {
                (*p).prev = self.cache;
                self.cache = p;
                self.cache_count += 1;
                return;
            }
            alloc::dealloc(p.cast::<u8>(), page_layout(size));
        }
    }

    /// The pages in use, from the current one back to the first.
    /// Whether no frame is on the stack: its only page, the top at the
    /// page's first slot.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        // SAFETY: the current page is live.
        unsafe {
            (*self.page).prev.is_null() && self.top == self.page.cast::<Value>().add(HEADER_SLOTS)
        }
    }

    fn pages(&self) -> impl Iterator<Item = *mut Page> + '_ {
        let mut p = self.page;
        std::iter::from_fn(move || {
            if p.is_null() {
                return None;
            }
            let cur = p;
            // SAFETY: a live page of this stack.
            p = unsafe { (*cur).prev };
            Some(cur)
        })
    }
}

impl Default for VmStack {
    fn default() -> Self {
        VmStack::new()
    }
}

impl Drop for VmStack {
    /// `zend_vm_stack_destroy` and `zend_vm_stack_destroy_caches`: every
    /// page freed (the frames on them were released by their returns).
    fn drop(&mut self) {
        let pages: Vec<*mut Page> = self.pages().collect();
        for p in pages {
            free_raw_page(p);
        }
        for mut p in [self.cache, self.fiber_cache] {
            while !p.is_null() {
                // SAFETY: a cached live page.
                let next = unsafe { (*p).prev };
                free_raw_page(p);
                p = next;
            }
        }
    }
}

/// Frees a page by its own recorded size.
fn free_raw_page(p: *mut Page) {
    // SAFETY: a live page allocated by `new_page` with this size.
    unsafe {
        let size = (*p).end.cast::<u8>().offset_from(p.cast::<u8>()) as usize;
        alloc::dealloc(p.cast::<u8>(), page_layout(size));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The header is C's (`scripts/c_layout.c` on PHP 8.5, x86-64), and a
    /// variable is `ZEND_CALL_VAR_NUM`'s slot.
    #[test]
    fn header_layout_is_cs() {
        assert_eq!(size_of::<ExecuteData>(), 80);
        assert_eq!(CALL_FRAME_SLOT, 5);
        assert_eq!(HEADER_SLOTS, 2);
        let mut s = VmStack::new();
        let call = s.push_call_frame(CALL_FRAME_SLOT + 3, call_info::TOP, ptr::null(), 2, 0);
        // SAFETY: the frame has three slots after its header.
        unsafe {
            assert_eq!(
                ExecuteData::var_num(call, 0)
                    .cast::<u8>()
                    .offset_from(call.cast::<u8>()),
                80
            );
            assert_eq!(
                ExecuteData::arg(call, 2)
                    .cast::<u8>()
                    .offset_from(call.cast::<u8>()),
                96
            );
            assert_eq!((*call).num_args(), 2);
            assert_eq!((*call).call_kind(), call_info::TOP);
            s.free_call_frame(call);
        }
    }

    /// A call bumps the top and a return lowers it; a frame that does not
    /// fit gets a page of its own, which its return gives back (and the
    /// next such frame reuses).
    #[test]
    fn push_bumps_and_free_lowers() {
        let mut s = VmStack::new();
        let start = s.top();
        let a = s.push_call_frame(10, 0, ptr::null(), 0, 0);
        assert_eq!(a.cast::<Value>(), start);
        let b = s.push_call_frame(7, 0, ptr::null(), 0, 0);
        // SAFETY: `a` has 10 slots.
        assert_eq!(b.cast::<Value>(), unsafe { start.add(10) });
        // SAFETY: `b` then `a` are the top frames.
        unsafe {
            s.free_call_frame(b);
            assert_eq!(s.top(), start.add(10));
            s.free_call_frame(a);
        }
        assert_eq!(s.top(), start);
        // A frame larger than the room left on the page.
        let big = s.push_call_frame(PAGE_SLOTS, 0, ptr::null(), 0, 0);
        // SAFETY: `big` is the top frame.
        unsafe {
            assert_ne!((*big).call_info() & call_info::ALLOCATED, 0);
            s.free_call_frame(big);
        }
        assert_eq!(s.top(), start);
        let small_fill = s.push_call_frame(PAGE_SLOTS - HEADER_SLOTS - 1, 0, ptr::null(), 0, 0);
        let spill = s.push_call_frame(4, 0, ptr::null(), 0, 0);
        // SAFETY: the two top frames, in order.
        unsafe {
            assert_ne!((*spill).call_info() & call_info::ALLOCATED, 0);
            s.free_call_frame(spill);
            s.free_call_frame(small_fill);
        }
        assert_eq!(s.top(), start);
    }

    /// The call flags live in the top 16 bits of `This`'s type info, with
    /// the type byte below them.
    #[test]
    fn call_flags_share_this_type_info() {
        let mut s = VmStack::new();
        let call = s.push_call_frame(
            CALL_FRAME_SLOT,
            call_info::HAS_THIS | call_info::CODE,
            ptr::null(),
            0,
            0,
        );
        // SAFETY: the top frame.
        unsafe {
            (*call).add_call_flag(call_info::RELEASE_THIS);
            assert_eq!(
                (*call).call_info() & 0xff,
                u32::from(php_runtime::ty::OBJECT)
            );
            assert_ne!((*call).call_info() & call_info::RELEASE_THIS, 0);
            (*call).del_call_flag(call_info::RELEASE_THIS);
            assert_eq!((*call).call_info() & call_info::RELEASE_THIS, 0);
            assert_eq!((*call).call_kind(), call_info::CODE);
            s.free_call_frame(call);
        }
    }
}

thread_local! {
    /// `EG(vm_stack)` of the thread's main execution: made on first use and
    /// kept for the thread (a fiber runs on a stack of its own, made
    /// current while it runs).
    static MAIN: std::cell::UnsafeCell<Option<Box<VmStack>>> = const { std::cell::UnsafeCell::new(None) };
    /// The stack calls are pushed on: the main one, or a running fiber's.
    static CURRENT: std::cell::Cell<*mut VmStack> = const { std::cell::Cell::new(ptr::null_mut()) };
}

/// The current VM stack (`EG(vm_stack)`): a running fiber's, else the
/// thread's main one (made on first use).
#[inline(always)]
#[must_use]
pub fn current() -> *mut VmStack {
    let s = CURRENT.with(std::cell::Cell::get);
    if s.is_null() {
        std::hint::cold_path();
        return init_main();
    }
    s
}

/// Makes the thread's main stack, current.
#[inline(never)]
fn init_main() -> *mut VmStack {
    let p = MAIN.with(|m| {
        // SAFETY: the cell is this thread's, used only here and set once.
        let slot = unsafe { &mut *m.get() };
        let b = slot.get_or_insert_with(|| Box::new(VmStack::new()));
        std::ptr::from_mut::<VmStack>(b)
    });
    CURRENT.with(|c| c.set(p));
    p
}

/// `zend_vm_stack_destroy` at request shutdown (`shutdown_executor`): the
/// thread's main stack is freed, every page with it, once no frame is on
/// it and it is current (no fiber runs); the next use makes a new one, as
/// `init_executor` does. Nothing otherwise (another VM of the thread still
/// has frames on it).
pub fn destroy_main() {
    // A VM another thread-local holds (php-cgi's prepared VM) is dropped
    // while the thread exits, after this stack's own thread-local may have
    // been: the stack went with it, and there is nothing left to free.
    let _ = MAIN.try_with(|m| {
        // SAFETY: the cell is this thread's; nothing else holds a reference
        // into it across this call.
        let slot = unsafe { &mut *m.get() };
        let Some(b) = slot.as_mut() else {
            return;
        };
        let main: *mut VmStack = std::ptr::from_mut::<VmStack>(b);
        if CURRENT.with(std::cell::Cell::get) != main || !b.is_empty() {
            return;
        }
        CURRENT.with(|c| c.set(ptr::null_mut()));
        *slot = None;
    });
}

/// Makes `stack` the current VM stack (a fiber switching in or out),
/// returning the one it replaces (`EG(vm_stack)` saved and restored by
/// `zend_fiber_switch_context`).
#[inline]
pub fn set_current(stack: *mut VmStack) -> *mut VmStack {
    let prev = current();
    CURRENT.with(|c| c.set(stack));
    prev
}
