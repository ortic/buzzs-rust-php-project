// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! The only module that talks to libpcre2 directly.
//!
//! Every `unsafe` block of the crate lives here, wrapped in small safe types
//! (`Code`, `MatchData`, `MatchContext`, `Tables`) whose invariants are
//! documented next to the type.  The rest of the crate only sees safe Rust.

use core::ffi::c_void;
use std::cell::{OnceCell, UnsafeCell};
use std::ptr::NonNull;

use pcre2_sys as sys;

pub(crate) use sys::{
    PCRE2_ANCHORED, PCRE2_CASELESS, PCRE2_DOLLAR_ENDONLY, PCRE2_DOTALL, PCRE2_DUPNAMES,
    PCRE2_ERROR_BACKSLASH_C_CALLER_DISABLED, PCRE2_ERROR_BADUTFOFFSET, PCRE2_ERROR_JIT_STACKLIMIT,
    PCRE2_ERROR_MATCHLIMIT, PCRE2_ERROR_NOMATCH, PCRE2_ERROR_NOMEMORY, PCRE2_ERROR_RECURSIONLIMIT,
    PCRE2_ERROR_UTF8_ERR1, PCRE2_ERROR_UTF8_ERR21, PCRE2_EXTENDED, PCRE2_EXTRA_CASELESS_RESTRICT,
    PCRE2_MULTILINE, PCRE2_NEVER_BACKSLASH_C, PCRE2_NOTEMPTY_ATSTART, PCRE2_NO_AUTO_CAPTURE,
    PCRE2_NO_UTF_CHECK, PCRE2_UCP, PCRE2_UNGREEDY, PCRE2_UNSET, PCRE2_UTF,
};

#[cfg(test)]
pub(crate) use sys::{PCRE2_ERROR_BADOFFSET, PCRE2_ERROR_INTERNAL};

/// Minimum size of the per-thread JIT stack (`PCRE_JIT_STACK_MIN_SIZE`).
const JIT_STACK_MIN_SIZE: usize = 32 * 1024;
/// Maximum size of the per-thread JIT stack (`PCRE_JIT_STACK_MAX_SIZE`).
const JIT_STACK_MAX_SIZE: usize = 192 * 1024;

/// Character tables produced by `pcre2_maketables()` for the current C
/// locale.  Compiled patterns keep a raw pointer to the tables, so a
/// [`Code`] compiled with them must hold an `Arc<Tables>` (see `regex.rs`).
#[derive(Debug)]
pub(crate) struct Tables {
    ptr: NonNull<u8>,
}

// SAFETY: the tables are an immutable byte block once built; PCRE2 only ever
// reads them, so sharing the pointer between threads is sound.
unsafe impl Send for Tables {}
// SAFETY: see `Send` above — the block is never mutated after creation.
unsafe impl Sync for Tables {}

impl Tables {
    /// Builds character tables from the process' current `LC_CTYPE` locale.
    pub(crate) fn for_current_locale() -> Option<Self> {
        // SAFETY: a NULL general context makes PCRE2 use malloc(); the call has
        // no other preconditions.
        let ptr = unsafe { sys::pcre2_maketables_8(std::ptr::null_mut()) };
        NonNull::new(ptr.cast_mut()).map(|ptr| Self { ptr })
    }
}

impl Drop for Tables {
    fn drop(&mut self) {
        // SAFETY: `ptr` came from pcre2_maketables with a NULL context and is
        // freed exactly once; every Code using it holds an Arc that keeps
        // `self` alive, so no compiled pattern can still reference it.
        unsafe { sys::pcre2_maketables_free_8(std::ptr::null_mut(), self.ptr.as_ptr()) };
    }
}

/// An owned, compiled PCRE2 pattern.
#[derive(Debug)]
pub(crate) struct Code {
    ptr: NonNull<sys::pcre2_code_8>,
}

// SAFETY: after compilation (and the optional JIT compilation, which needs
// `&mut self`) a pcre2_code is read-only; PCRE2 documents that compiled
// patterns may be shared between threads for matching.
unsafe impl Send for Code {}
// SAFETY: see `Send` above.
unsafe impl Sync for Code {}

/// A failed `pcre2_compile()`: error number and offset into the pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RawCompileError {
    pub code: i32,
    pub offset: usize,
}

impl Code {
    /// Compiles `pattern` with the given main and extra options.
    pub(crate) fn compile(
        pattern: &[u8],
        options: u32,
        extra_options: u32,
        tables: Option<&Tables>,
    ) -> Result<Self, RawCompileError> {
        // SAFETY: NULL general context → malloc-based compile context.
        let ctx = unsafe { sys::pcre2_compile_context_create_8(std::ptr::null_mut()) };
        if ctx.is_null() {
            return Err(RawCompileError {
                code: PCRE2_ERROR_NOMEMORY,
                offset: 0,
            });
        }
        if let Some(t) = tables {
            // SAFETY: ctx is a valid context; the tables pointer is valid for
            // the lifetime of the resulting code (the caller keeps it alive).
            unsafe { sys::pcre2_set_character_tables_8(ctx, t.ptr.as_ptr()) };
        }
        // SAFETY: ctx is a valid compile context.
        unsafe { sys::pcre2_set_compile_extra_options_8(ctx, extra_options) };
        let mut errcode: i32 = 0;
        let mut erroffset: usize = 0;
        // SAFETY: pattern pointer/length describe a live slice (an empty one
        // is given a real address, see `nonempty_ptr`); the out-params are
        // valid stack locations; ctx is valid.
        let code = unsafe {
            sys::pcre2_compile_8(
                nonempty_ptr(pattern),
                pattern.len(),
                options,
                &raw mut errcode,
                &raw mut erroffset,
                ctx,
            )
        };
        // SAFETY: ctx was created above and is not used afterwards.
        unsafe { sys::pcre2_compile_context_free_8(ctx) };
        NonNull::new(code)
            .map(|ptr| Self { ptr })
            .ok_or(RawCompileError {
                code: errcode,
                offset: erroffset,
            })
    }

    /// Runs `pcre2_jit_compile(PCRE2_JIT_COMPLETE)`; returns PCRE2's result code.
    pub(crate) fn jit_compile(&mut self) -> i32 {
        // SAFETY: `&mut self` guarantees exclusive access while PCRE2 attaches
        // the JIT code to the pattern.
        unsafe { sys::pcre2_jit_compile_8(self.ptr.as_ptr(), sys::PCRE2_JIT_COMPLETE) }
    }

    fn info_u32(&self, what: u32) -> Result<u32, i32> {
        let mut out: u32 = 0;
        // SAFETY: the requested item is documented to be a uint32_t.
        let rc = unsafe {
            sys::pcre2_pattern_info_8(self.ptr.as_ptr(), what, (&raw mut out).cast::<c_void>())
        };
        if rc < 0 {
            Err(rc)
        } else {
            Ok(out)
        }
    }

    /// `PCRE2_INFO_HASBACKSLASHC`: whether the pattern uses `\C`.
    pub(crate) fn has_backslash_c(&self) -> Result<bool, i32> {
        self.info_u32(sys::PCRE2_INFO_HASBACKSLASHC).map(|v| v != 0)
    }

    /// `PCRE2_INFO_ALLOPTIONS`: the options in force, including those
    /// in-pattern verbs such as `(*UTF)` set.
    pub(crate) fn all_options(&self) -> Result<u32, i32> {
        self.info_u32(sys::PCRE2_INFO_ALLOPTIONS)
    }

    /// `PCRE2_INFO_CAPTURECOUNT`.
    pub(crate) fn capture_count(&self) -> Result<u32, i32> {
        self.info_u32(sys::PCRE2_INFO_CAPTURECOUNT)
    }

    /// `PCRE2_INFO_NAMECOUNT`.
    pub(crate) fn name_count(&self) -> Result<u32, i32> {
        self.info_u32(sys::PCRE2_INFO_NAMECOUNT)
    }

    /// `PCRE2_INFO_JITSIZE` (0 when the pattern has no JIT code).
    pub(crate) fn jit_size(&self) -> usize {
        let mut out: usize = 0;
        // SAFETY: PCRE2_INFO_JITSIZE writes a size_t.
        let rc = unsafe {
            sys::pcre2_pattern_info_8(
                self.ptr.as_ptr(),
                sys::PCRE2_INFO_JITSIZE,
                (&raw mut out).cast::<c_void>(),
            )
        };
        if rc == 0 {
            out
        } else {
            0
        }
    }

    /// The name table as `(group number, name)` pairs, in PCRE2's
    /// (alphabetical) table order.
    pub(crate) fn name_table(&self) -> Result<Vec<(u16, Vec<u8>)>, i32> {
        let count = self.name_count()?;
        if count == 0 {
            return Ok(Vec::new());
        }
        let entry_size = self.info_u32(sys::PCRE2_INFO_NAMEENTRYSIZE)? as usize;
        let mut table: *const u8 = std::ptr::null();
        // SAFETY: PCRE2_INFO_NAMETABLE writes a PCRE2_SPTR.
        let rc = unsafe {
            sys::pcre2_pattern_info_8(
                self.ptr.as_ptr(),
                sys::PCRE2_INFO_NAMETABLE,
                (&raw mut table).cast::<c_void>(),
            )
        };
        if rc < 0 {
            return Err(rc);
        }
        if table.is_null() {
            return Ok(Vec::new());
        }
        // SAFETY: the name table is `count * entry_size` bytes owned by the
        // pattern, which outlives this borrow.
        let bytes = unsafe { std::slice::from_raw_parts(table, count as usize * entry_size) };
        Ok(bytes
            .chunks_exact(entry_size)
            .map(|entry| {
                let number = u16::from_be_bytes([entry[0], entry[1]]);
                let name = &entry[2..];
                let len = name.iter().position(|&b| b == 0).unwrap_or(name.len());
                (number, name[..len].to_vec())
            })
            .collect())
    }
}

impl Drop for Code {
    fn drop(&mut self) {
        // SAFETY: the pointer came from pcre2_compile and is freed only here.
        unsafe { sys::pcre2_code_free_8(self.ptr.as_ptr()) };
    }
}

/// Per-thread JIT stack shared by all match contexts, like PHP's `jit_stack`.
struct JitStack {
    ptr: NonNull<sys::pcre2_jit_stack_8>,
}

impl Drop for JitStack {
    fn drop(&mut self) {
        // SAFETY: created by pcre2_jit_stack_create, freed once at thread exit.
        // Match contexts referencing it never outlive the call that made them.
        unsafe { sys::pcre2_jit_stack_free_8(self.ptr.as_ptr()) };
    }
}

/// Whether the byte after the non-empty `bytes` would be on another page:
/// their end is a multiple of 4096 (every page size is). PCRE2's
/// vectorised scans (aarch64 NEON, libpcre2 10.46) read the aligned
/// 16-byte block at the current position even when it is the subject's
/// end; php-src's subjects always have a readable NUL there (a
/// `zend_string` is terminated), but a byte string here may end right
/// before an unmapped page, and such a scan then faults: an intermittent
/// crash of the Laravel app's feature tests, depending on where the
/// allocator put a subject.
#[inline]
pub(crate) fn ends_on_page_boundary(bytes: &[u8]) -> bool {
    !bytes.is_empty() && (bytes.as_ptr() as usize).wrapping_add(bytes.len()) % 4096 == 0
}

/// `bytes` followed by a NUL, in a buffer of its own: the subject's bytes
/// with a readable byte after them (see [`ends_on_page_boundary`]). Made
/// once per `preg_*()` call (`Exec::new`), not once per match: a
/// `preg_match_all()` over a subject that ends on a page boundary matches
/// it again for every match it finds.
#[cold]
#[inline(never)]
pub(crate) fn padded_copy(bytes: &[u8]) -> Vec<u8> {
    #[cfg(test)]
    PADDED_COPIES.with(|n| n.set(n.get() + 1));
    let mut v = Vec::with_capacity(bytes.len() + 1);
    v.extend_from_slice(bytes);
    v.push(0);
    v
}

#[cfg(test)]
thread_local! {
    /// How many times this thread made a [`padded_copy`] (the tests).
    pub(crate) static PADDED_COPIES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

thread_local! {
    static JIT_STACK: OnceCell<Option<JitStack>> = const { OnceCell::new() };
}

/// A match context carrying the backtrack / depth limits and JIT stack.
///
/// It is intentionally `!Send` (it holds a pointer to the thread-local JIT
/// stack) and is only ever created for the duration of one API call.
#[derive(Debug)]
pub(crate) struct MatchContext {
    ptr: NonNull<sys::pcre2_match_context_8>,
}

impl MatchContext {
    /// Creates a context with PHP's `pcre.backtrack_limit`,
    /// `pcre.recursion_limit` and (when `jit`) the shared JIT stack.
    pub(crate) fn new(match_limit: u32, depth_limit: u32, jit: bool) -> Option<Self> {
        // SAFETY: NULL general context → malloc.
        let ptr = NonNull::new(unsafe { sys::pcre2_match_context_create_8(std::ptr::null_mut()) })?;
        // SAFETY: ptr is a valid match context for all three setters.
        unsafe {
            sys::pcre2_set_match_limit_8(ptr.as_ptr(), match_limit);
            sys::pcre2_set_depth_limit_8(ptr.as_ptr(), depth_limit);
        }
        if jit {
            JIT_STACK.with(|cell| {
                let stack = cell.get_or_init(|| {
                    // SAFETY: plain allocation call with valid sizes.
                    let raw = unsafe {
                        sys::pcre2_jit_stack_create_8(
                            JIT_STACK_MIN_SIZE,
                            JIT_STACK_MAX_SIZE,
                            std::ptr::null_mut(),
                        )
                    };
                    NonNull::new(raw).map(|ptr| JitStack { ptr })
                });
                if let Some(stack) = stack {
                    // SAFETY: both pointers are valid; the stack lives until
                    // thread exit, which outlasts this (non-Send) context.
                    unsafe {
                        sys::pcre2_jit_stack_assign_8(
                            ptr.as_ptr(),
                            None,
                            stack.ptr.as_ptr().cast::<c_void>(),
                        );
                    }
                }
            });
        }
        Some(Self { ptr })
    }
}

impl Drop for MatchContext {
    fn drop(&mut self) {
        // SAFETY: created by pcre2_match_context_create, freed once.
        unsafe { sys::pcre2_match_context_free_8(self.ptr.as_ptr()) };
    }
}

/// Sixteen readable bytes on a 16-byte boundary, the address an empty
/// subject or pattern is passed as ([`nonempty_ptr`]).
#[repr(align(16))]
struct EmptyBytes([u8; 16]);

/// See [`EmptyBytes`].
static EMPTY_BYTES: EmptyBytes = EmptyBytes([0; 16]);

/// `bytes.as_ptr()`, except that an empty slice gives the address of
/// [`EMPTY_BYTES`] instead of Rust's dangling non-null pointer (`0x1` for
/// bytes). PCRE2's vectorised scans (aarch64 NEON, libpcre2 10.46) read the
/// aligned 16-byte block around the subject pointer before they look at
/// the length: harmless for any real address (the block is on the same
/// page), a fault at address 0 for `0x1`, which crashed every match
/// against an empty string where such a scan applies (`preg_match('/\0/i',
/// '')`).
#[inline]
fn nonempty_ptr(bytes: &[u8]) -> *const u8 {
    if bytes.is_empty() {
        EMPTY_BYTES.0.as_ptr()
    } else {
        bytes.as_ptr()
    }
}

/// The match data and match context every match of this thread uses in
/// turn (php-src's `PCRE_G(mctx)` and `mdata`, with `mdata_used`).
struct Pool {
    /// A match is running with them: `md` and `ctx` stay as they are.
    busy: bool,
    /// The context's limits and JIT flag.
    limits: (u32, u32, bool),
    ctx: Option<MatchContext>,
    /// Used by every pattern with as many groups or fewer.
    md: Option<MatchData>,
}

/// Minimum ovector capacity for pooled match data, matching C PHP's
/// `pcre2_match_data_create(32, NULL)` in `ext/pcre/php_pcre.c` so patterns
/// with 1..31 capture groups reuse the same block without reallocating.
const MIN_POOLED_PAIRS: usize = 32;

thread_local! {
    static POOL: UnsafeCell<Pool> = const {
        UnsafeCell::new(Pool {
            busy: false,
            limits: (0, 0, false),
            ctx: None,
            md: None,
        })
    };
}

/// What a running match works with ([`acquire`]).
pub(crate) struct Acquired {
    /// Not dropped by themselves: [`Acquired`]'s drop frees its own ones,
    /// the pool keeps its.
    pub(crate) md: std::mem::ManuallyDrop<MatchData>,
    pub(crate) ctx: std::mem::ManuallyDrop<MatchContext>,
    pooled: bool,
}

/// Match data for a pattern of `pairs` pairs and a match context with
/// `limits` (match limit, depth limit, JIT flag): the pool's, unless a
/// match is running with them (this one starts in its callback), which
/// makes its own. `None` on allocation failure.
#[inline]
pub(crate) fn acquire(pairs: usize, limits: (u32, u32, bool)) -> Option<Acquired> {
    POOL.with(|cell| {
        // SAFETY: thread-local `POOL` is only accessed here, in `fill_pool`
        // and in `Acquired::drop`, none of which runs inside another.
        let p = unsafe { &mut *cell.get() };
        if p.busy {
            return Some(Acquired {
                md: std::mem::ManuallyDrop::new(MatchData::with_capacity(pairs)?),
                ctx: std::mem::ManuallyDrop::new(MatchContext::new(limits.0, limits.1, limits.2)?),
                pooled: false,
            });
        }
        if p.limits != limits || p.ctx.is_none() || p.md.as_ref().is_none_or(|m| m.capacity < pairs)
        {
            fill_pool(p, pairs, limits)?;
        }
        let (md, ctx) = (p.md.as_ref()?, p.ctx.as_ref()?);
        // Second handles of the pool's blocks: it neither frees nor hands
        // them out while `busy` is set, and these are never dropped.
        let (md, ctx) = (
            MatchData {
                ptr: md.ptr,
                pairs,
                capacity: md.capacity,
            },
            MatchContext { ptr: ctx.ptr },
        );
        p.busy = true;
        Some(Acquired {
            md: std::mem::ManuallyDrop::new(md),
            ctx: std::mem::ManuallyDrop::new(ctx),
            pooled: true,
        })
    })
}

/// Makes what of the pool is missing, too small or has other limits.
#[cold]
#[inline(never)]
fn fill_pool(p: &mut Pool, pairs: usize, limits: (u32, u32, bool)) -> Option<()> {
    if p.md.as_ref().is_none_or(|m| m.capacity < pairs) {
        p.md = Some(MatchData::with_capacity(pairs)?);
    }
    if p.ctx.is_none() || p.limits != limits {
        p.ctx = Some(MatchContext::new(limits.0, limits.1, limits.2)?);
        p.limits = limits;
    }
    Some(())
}

impl Drop for Acquired {
    #[inline]
    fn drop(&mut self) {
        if self.pooled {
            POOL.with(|cell| {
                // SAFETY: as in `acquire`.
                unsafe { (*cell.get()).busy = false };
            });
        } else {
            // SAFETY: this match's own blocks, dropped once, here.
            unsafe {
                std::mem::ManuallyDrop::drop(&mut self.md);
                std::mem::ManuallyDrop::drop(&mut self.ctx);
            }
        }
    }
}

/// Match data (ovector + mark) for one pattern: `pairs` pairs of offsets
/// are the pattern's (its groups and the whole match); the block may hold
/// more (`capacity`) when it was made for a pattern with more groups.
#[derive(Debug)]
pub(crate) struct MatchData {
    ptr: NonNull<sys::pcre2_match_data_8>,
    pairs: usize,
    capacity: usize,
}

impl MatchData {
    /// `pcre2_match_data_create(max(pairs, 32), NULL)`.
    pub(crate) fn with_capacity(pairs: usize) -> Option<Self> {
        let wanted = pairs.max(MIN_POOLED_PAIRS);
        let req = u32::try_from(wanted).unwrap_or(u32::MAX);
        // SAFETY: NULL general context → malloc.
        let ptr =
            NonNull::new(unsafe { sys::pcre2_match_data_create_8(req, std::ptr::null_mut()) })?;
        // SAFETY: ptr is valid match data.
        let capacity = unsafe { sys::pcre2_get_ovector_count_8(ptr.as_ptr()) } as usize;
        if capacity < pairs {
            // SAFETY: freshly allocated above and not returned.
            unsafe { sys::pcre2_match_data_free_8(ptr.as_ptr()) };
            return None;
        }
        Some(Self {
            ptr,
            pairs,
            capacity,
        })
    }

    /// Runs `pcre2_match()` (which itself dispatches to JIT code when the
    /// pattern has it and the options allow).  Returns PCRE2's result code.
    pub(crate) fn run(
        &mut self,
        code: &Code,
        subject: &[u8],
        start: usize,
        options: u32,
        ctx: &MatchContext,
    ) -> i32 {
        // SAFETY: all pointers are valid for the duration of the call; the
        // subject slice is live (an empty one is given a real address, see
        // `nonempty_ptr`, and the byte after a non-empty one is readable:
        // `Exec` passes a subject that ends on a page boundary as its
        // `padded_copy`) and its exact length is passed; PCRE2 checks `start`
        // against the length itself (PCRE2_ERROR_BADOFFSET). Nothing keeps
        // the subject's address past the call (only the ovector's offsets
        // and the mark, which is in the pattern, are read afterwards).
        unsafe {
            sys::pcre2_match_8(
                code.ptr.as_ptr(),
                nonempty_ptr(subject),
                subject.len(),
                start,
                options,
                self.ptr.as_ptr(),
                ctx.ptr.as_ptr(),
            )
        }
    }

    /// `pcre2_jit_match()`: the match of a pattern with JIT code, without
    /// `pcre2_match()`'s entry checks (what `php_pcre_match_impl` calls for
    /// `PCRE2_NO_UTF_CHECK` alone). `start` must not be past the subject
    /// (`pcre2_jit_match()` does not check it).
    pub(crate) fn run_jit(
        &mut self,
        code: &Code,
        subject: &[u8],
        start: usize,
        ctx: &MatchContext,
    ) -> i32 {
        debug_assert!(start <= subject.len());
        // SAFETY: as `run`; the pattern has JIT code (the caller checked
        // `Regex::is_jit`), so `pcre2_jit_match` cannot answer
        // `PCRE2_ERROR_JIT_BADOPTION`, and `start` is within the subject.
        unsafe {
            sys::pcre2_jit_match_8(
                code.ptr.as_ptr(),
                nonempty_ptr(subject),
                subject.len(),
                start,
                PCRE2_NO_UTF_CHECK,
                self.ptr.as_ptr(),
                ctx.ptr.as_ptr(),
            )
        }
    }

    /// The full ovector (`2 * pairs` offsets) of the last match.
    pub(crate) fn ovector(&self) -> &[usize] {
        // SAFETY: the ovector has exactly `pairs` pairs and lives as long as
        // the match data, which `&self` borrows.
        unsafe {
            let p = sys::pcre2_get_ovector_pointer_8(self.ptr.as_ptr());
            std::slice::from_raw_parts(p, self.pairs * 2)
        }
    }

    /// The `(*MARK)` name of the last match, if any.
    pub(crate) fn has_mark(&self) -> bool {
        // SAFETY: ptr is valid match data.
        !unsafe { sys::pcre2_get_mark_8(self.ptr.as_ptr()) }.is_null()
    }

    /// The `(*MARK)` name of the last match, if any.
    pub(crate) fn mark(&self) -> Option<Vec<u8>> {
        // SAFETY: ptr is valid match data; the returned pointer (if any) is a
        // NUL-terminated name preceded by its length, inside the pattern.
        let p = unsafe { sys::pcre2_get_mark_8(self.ptr.as_ptr()) };
        if p.is_null() {
            return None;
        }
        // SAFETY: PCRE2 guarantees the mark is NUL-terminated and that the
        // code unit before it holds its length; we scan for the NUL.
        let name = unsafe { std::ffi::CStr::from_ptr(p.cast()) };
        Some(name.to_bytes().to_vec())
    }
}

impl Drop for MatchData {
    fn drop(&mut self) {
        // SAFETY: created by pcre2_match_data_create_from_pattern, freed once.
        unsafe { sys::pcre2_match_data_free_8(self.ptr.as_ptr()) };
    }
}

/// `pcre2_get_error_message()` for a compile or match error code.
pub(crate) fn error_message(code: i32) -> Vec<u8> {
    let mut buf = [0u8; 256];
    // SAFETY: buffer pointer/length describe a writable stack array.
    let rc = unsafe { sys::pcre2_get_error_message_8(code, buf.as_mut_ptr(), buf.len()) };
    let len = usize::try_from(rc).unwrap_or_else(|_| buf.iter().position(|&b| b == 0).unwrap_or(0));
    buf[..len.min(buf.len())].to_vec()
}

/// A string-valued `pcre2_config()` item.
fn config_string(what: u32) -> String {
    // SAFETY: a NULL `where` asks for the required buffer size (code units,
    // including the terminating NUL).
    let needed = unsafe { sys::pcre2_config_8(what, std::ptr::null_mut()) };
    let Ok(needed) = usize::try_from(needed) else {
        return String::new();
    };
    let mut buf = vec![0u8; needed.max(1)];
    // SAFETY: the buffer has the size PCRE2 just asked for.
    let rc = unsafe { sys::pcre2_config_8(what, buf.as_mut_ptr().cast::<c_void>()) };
    if rc <= 0 {
        return String::new();
    }
    let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..len]).into_owned()
}

/// `PCRE2_CONFIG_VERSION`, e.g. `"10.42 2022-12-11"`.
pub(crate) fn version() -> String {
    config_string(sys::PCRE2_CONFIG_VERSION)
}

/// `PCRE2_CONFIG_UNICODE_VERSION`, e.g. `"14.0.0"`.
pub(crate) fn unicode_version() -> String {
    config_string(sys::PCRE2_CONFIG_UNICODE_VERSION)
}

/// `PCRE2_CONFIG_JITTARGET`, if JIT support is compiled in.
pub(crate) fn jit_target() -> Option<String> {
    if jit_support() {
        Some(config_string(sys::PCRE2_CONFIG_JITTARGET))
    } else {
        None
    }
}

/// `PCRE2_CONFIG_JIT`.
pub(crate) fn jit_support() -> bool {
    let mut flag: u32 = 0;
    // SAFETY: PCRE2_CONFIG_JIT writes a uint32_t.
    let rc =
        unsafe { sys::pcre2_config_8(sys::PCRE2_CONFIG_JIT, (&raw mut flag).cast::<c_void>()) };
    rc >= 0 && flag != 0
}
