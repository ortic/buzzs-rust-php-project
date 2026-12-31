// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! The only module that talks to the PCRE2 engine: pcre2-oxide, a port of
//! PCRE2 to safe Rust, through its `raw` module (the functions of
//! `pcre2.h`). The rest of the crate sees [`Code`], [`MatchData`] and
//! [`MatchContext`].
//!
//! PHP sees php-src built against a PCRE2 without a JIT
//! (`HAVE_PCRE_JIT_SUPPORT` undefined): every result, error and limit is
//! that of `pcre2_match()`'s interpreter. Inside, pcre2-oxide-jit gives a
//! pattern that it covers (8-bit, not UTF) native code once the pattern's
//! searches have looked at 64 KiB of text; the native code counts its
//! backtracking as the interpreter counts its frames, so it stops where
//! the interpreter stops and answers as it does.
//!
//! php-src gives PCRE2 the system allocator for its compiled patterns and
//! for the match data it keeps between calls (`gctx`, `pemalloc`), so
//! neither shows in `memory_get_usage()` nor counts against
//! `memory_limit`. Here they are blocks of Rust's allocator, which
//! php-memlimit counts: a match, and the release of a match data block,
//! run in [`uncharged`].

use std::cell::Cell;

use pcre2_oxide::raw::{self, memory::Heap, PatternInfo};
use pcre2_oxide_jit::JitExt;

pub(crate) use pcre2_oxide::raw::{
    PCRE2_ANCHORED, PCRE2_CASELESS, PCRE2_DOLLAR_ENDONLY, PCRE2_DOTALL, PCRE2_DUPNAMES,
    PCRE2_ERROR_BACKSLASH_C_CALLER_DISABLED, PCRE2_ERROR_BADUTFOFFSET, PCRE2_ERROR_JIT_STACKLIMIT,
    PCRE2_ERROR_MATCHLIMIT, PCRE2_ERROR_NOMATCH, PCRE2_ERROR_RECURSIONLIMIT, PCRE2_ERROR_UTF8_ERR1,
    PCRE2_ERROR_UTF8_ERR21, PCRE2_EXTENDED, PCRE2_EXTRA_CASELESS_RESTRICT, PCRE2_MULTILINE,
    PCRE2_NEVER_BACKSLASH_C, PCRE2_NOTEMPTY_ATSTART, PCRE2_NO_AUTO_CAPTURE, PCRE2_NO_UTF_CHECK,
    PCRE2_UCP, PCRE2_UNGREEDY, PCRE2_UNSET, PCRE2_UTF,
};

#[cfg(test)]
pub(crate) use pcre2_oxide::raw::{PCRE2_ERROR_BADOFFSET, PCRE2_ERROR_INTERNAL};

/// Runs `f` with what it allocates and frees left out of
/// `memory_get_usage()`, as the blocks of PCRE2's `pemalloc` general
/// context are in php-src: the net change does not show, and a block above
/// the Zend heap's large size is not checked against `memory_limit`.
#[inline]
pub(crate) fn uncharged<R>(f: impl FnOnce() -> R) -> R {
    php_memlimit::persistent(|| php_memlimit::uncounted(f))
}

/// [`uncharged`] for what the thread keeps from one request to the next and
/// makes when it is first needed.
fn pooled<R>(f: impl FnOnce() -> R) -> R {
    php_memlimit::cached(|| php_memlimit::uncounted(f))
}

/// An owned, compiled PCRE2 pattern.
#[derive(Debug)]
pub(crate) struct Code(raw::Code);

/// A failed `pcre2_compile()`: error number and offset into the pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RawCompileError {
    pub code: i32,
    pub offset: usize,
}

impl Code {
    /// Compiles `pattern` with the given main and extra options and, for a
    /// locale other than C, its character tables.
    pub(crate) fn compile(
        pattern: &[u8],
        options: u32,
        extra_options: u32,
        tables: Option<&crate::tables::Tables>,
    ) -> Result<Self, RawCompileError> {
        let mut ctx = raw::CompileContext::new();
        if let Some(t) = tables {
            ctx.set_character_tables(Some(t.shared()));
        }
        ctx.set_compile_extra_options(extra_options);
        raw::compile(pattern, options, Some(&ctx))
            .map(|code| {
                // A pattern without native code (one that the generator does
                // not cover, or `(*NO_JIT)`) stays on the interpreter.
                raw::make_native_within(|make| pooled(make));
                let _ = code.jit_when_hot();
                Self(code)
            })
            .map_err(|e| RawCompileError {
                code: e.code,
                offset: e.offset,
            })
    }

    fn info_u32(&self, what: u32) -> Result<u32, i32> {
        match raw::pattern_info(&self.0, what)? {
            PatternInfo::Number(n) => Ok(n),
            _ => Err(raw::PCRE2_ERROR_BADOPTION),
        }
    }

    /// `PCRE2_INFO_HASBACKSLASHC`: whether the pattern uses `\C`.
    pub(crate) fn has_backslash_c(&self) -> Result<bool, i32> {
        self.info_u32(raw::PCRE2_INFO_HASBACKSLASHC).map(|v| v != 0)
    }

    /// `PCRE2_INFO_ALLOPTIONS`: the options in force, including those
    /// in-pattern verbs such as `(*UTF)` set.
    pub(crate) fn all_options(&self) -> Result<u32, i32> {
        self.info_u32(raw::PCRE2_INFO_ALLOPTIONS)
    }

    /// `PCRE2_INFO_CAPTURECOUNT`.
    pub(crate) fn capture_count(&self) -> Result<u32, i32> {
        self.info_u32(raw::PCRE2_INFO_CAPTURECOUNT)
    }

    /// `PCRE2_INFO_NAMECOUNT`.
    pub(crate) fn name_count(&self) -> Result<u32, i32> {
        self.info_u32(raw::PCRE2_INFO_NAMECOUNT)
    }

    /// The compiled bytecode and header (`pcre2_real_code`), for compile-time
    /// inspection (fast-path classification and `(*MARK)` detection).
    #[inline]
    pub(crate) fn real_code(&self) -> raw::internal::RealCode<'_, u8> {
        self.0.real_code()
    }

    /// The name table as `(group number, name)` pairs, in PCRE2's
    /// (alphabetical) table order.
    pub(crate) fn name_table(&self) -> Result<Vec<(u16, Vec<u8>)>, i32> {
        let count = self.name_count()? as usize;
        if count == 0 {
            return Ok(Vec::new());
        }
        let entry_size = self.info_u32(raw::PCRE2_INFO_NAMEENTRYSIZE)? as usize;
        let PatternInfo::NameTable(table) = raw::pattern_info(&self.0, raw::PCRE2_INFO_NAMETABLE)?
        else {
            return Err(raw::PCRE2_ERROR_BADOPTION);
        };
        if entry_size < 3 {
            return Ok(Vec::new());
        }
        Ok(table
            .chunks_exact(entry_size)
            .take(count)
            .map(|entry| {
                let number = u16::from_be_bytes([entry[0], entry[1]]);
                let name = &entry[2..];
                let len = name.iter().position(|&b| b == 0).unwrap_or(name.len());
                (number, name[..len].to_vec())
            })
            .collect())
    }
}

/// The match limits PHP's `pcre.backtrack_limit` and `pcre.recursion_limit`
/// set (`pcre2_set_match_limit()`, `pcre2_set_depth_limit()`). A call of PHP
/// keeps the two in place of php-src's `mctx`, and only a match that takes
/// the full way makes all the settings of a match context from them.
#[derive(Clone, Copy, Debug)]
pub(crate) struct MatchContext {
    match_limit: u32,
    depth_limit: u32,
}

impl MatchContext {
    /// A default match context with PHP's limits.
    #[inline]
    pub(crate) fn new(match_limit: u32, depth_limit: u32) -> Self {
        Self {
            match_limit,
            depth_limit,
        }
    }

    /// The settings that a match of pcre2-oxide reads from a match context.
    #[inline]
    fn settings(self) -> raw::MatchSettings<'static> {
        raw::MatchSettings {
            match_limit: self.match_limit,
            depth_limit: self.depth_limit,
            ..raw::MatchSettings::default()
        }
    }
}

/// Minimum ovector capacity for pooled match data, matching C PHP's
/// `pcre2_match_data_create(32, NULL)` in `ext/pcre/php_pcre.c` so patterns
/// with 1..31 capture groups reuse the same block without reallocating.
const MIN_POOLED_PAIRS: usize = 32;

thread_local! {
    /// The match data of the last match that finished (php-src's
    /// `PCRE_G(mdata)`): its block and the frames vector a match grew in
    /// it are used again by the next match. It is boxed, so that taking it
    /// and putting it back moves a pointer.
    static POOL: Cell<Option<Box<MatchData>>> = const { Cell::new(None) };
}

/// Match data (ovector + mark) for one pattern: `pairs` pairs of offsets
/// are the pattern's (its groups and the whole match); the block may hold
/// more (`capacity`) when it was made for a pattern with more groups.
#[derive(Debug)]
pub(crate) struct MatchData {
    md: raw::MatchData,
    pairs: usize,
    capacity: usize,
}

impl MatchData {
    /// `pcre2_match_data_create(max(pairs, 32), NULL)`; `None` when the
    /// allocation fails or the block cannot hold `pairs` pairs. The box is
    /// one block of php-src's `pcre2_match_data` too, so it is uncharged.
    fn with_capacity(pairs: usize) -> Option<Box<Self>> {
        let wanted = pairs.max(MIN_POOLED_PAIRS);
        let req = u32::try_from(wanted).unwrap_or(u32::MAX);
        let md = pooled(|| raw::MatchData::new_in(req, Heap))?;
        let capacity = md.ovector_count() as usize;
        if capacity < pairs {
            uncharged(|| drop(md));
            return None;
        }
        Some(pooled(|| {
            Box::new(Self {
                md,
                pairs,
                capacity,
            })
        }))
    }

    /// Match data for a pattern of `pairs` pairs, from the pool when it
    /// holds a block that big, made otherwise; it goes back to the pool when
    /// the [`Pooled`] guard drops. A match started while another one runs
    /// (from a callback) makes its own. `None` on allocation failure.
    #[inline]
    pub(crate) fn acquire(pairs: usize) -> Option<Pooled> {
        let pooled = POOL.with(|p| match p.take() {
            Some(mut md) if md.capacity >= pairs => {
                md.pairs = pairs;
                Some(md)
            }
            small => {
                p.set(small);
                None
            }
        });
        let md = match pooled {
            Some(md) => md,
            None => Self::with_capacity(pairs)?,
        };
        Some(Pooled(Some(md)))
    }

    /// `pcre2_match()`. Returns PCRE2's result code.
    pub(crate) fn run(
        &mut self,
        code: &Code,
        subject: &[u8],
        start: usize,
        options: u32,
        ctx: &MatchContext,
    ) -> i32 {
        // Native code that needs no larger buffer of frames asks for no
        // memory, so it runs without the scopes of `uncharged`, which
        // cost a short match more than its code.
        let (code, md) = (&code.0, &mut self.md);
        let settings = ctx.settings();
        if let Some(rc) = raw::match_direct_in(code, subject, start, options, &settings, md) {
            return rc;
        }
        uncharged(|| raw::match_in(code, subject, start, options, &settings, md))
    }

    /// `run()` of a search that worked out the direct way of its matches
    /// when it began (`direct_search()`), with the pattern, the subject and
    /// the context of that.
    #[inline]
    pub(crate) fn run_direct(
        &mut self,
        search: &DirectSearch<'_>,
        code: &Code,
        subject: &[u8],
        start: usize,
        options: u32,
        ctx: &MatchContext,
    ) -> i32 {
        let md = &mut self.md;
        if let Some(rc) = search.0.run(start, options, md) {
            return rc;
        }
        let settings = ctx.settings();
        uncharged(|| raw::match_in(&code.0, subject, start, options, &settings, md))
    }

    /// The `2 * pairs` offsets of the last match.
    #[inline]
    pub(crate) fn ovector(&self) -> &[usize] {
        &self.md.ovector()[..self.pairs * 2]
    }

    /// The `(*MARK)` name of the last match of `code`, if any.
    #[inline]
    pub(crate) fn mark(&self, code: &Code) -> Option<Vec<u8>> {
        self.md.mark(&code.0).map(<[u8]>::to_vec)
    }

    /// Whether the last match of `code` has a `(*MARK)` name.
    #[inline]
    pub(crate) fn has_mark(&self, code: &Code) -> bool {
        self.md.mark(&code.0).is_some()
    }
}

/// php-pcre: what the matches of a search of a pattern with native code in
/// a subject take the direct way with, worked out once.
#[derive(Clone, Copy)]
pub(crate) struct DirectSearch<'a>(raw::DirectSearch<'a>);

/// The direct way of the matches of `code` in `subject` under `ctx`, once
/// the pattern has native code that they may take.
#[inline]
pub(crate) fn direct_search<'a>(
    code: &'a Code,
    subject: &'a [u8],
    ctx: &MatchContext,
) -> Option<DirectSearch<'a>> {
    raw::DirectSearch::new(&code.0, subject, &ctx.settings()).map(DirectSearch)
}

/// A [`MatchData`] that goes back to the pool when it drops: the larger
/// block is kept, the other one freed.
#[derive(Debug)]
pub(crate) struct Pooled(Option<Box<MatchData>>);

impl std::ops::Deref for Pooled {
    type Target = MatchData;

    fn deref(&self) -> &MatchData {
        // Only `drop` empties it.
        self.0
            .as_deref()
            .unwrap_or_else(|| unreachable!("pooled match data taken"))
    }
}

impl std::ops::DerefMut for Pooled {
    fn deref_mut(&mut self) -> &mut MatchData {
        self.0
            .as_deref_mut()
            .unwrap_or_else(|| unreachable!("pooled match data taken"))
    }
}

impl Drop for Pooled {
    fn drop(&mut self) {
        let Some(md) = self.0.take() else { return };
        let free = POOL.with(|p| match p.take() {
            Some(old) if old.capacity >= md.capacity => {
                p.set(Some(old));
                Some(md)
            }
            old => {
                p.set(Some(md));
                old
            }
        });
        if let Some(free) = free {
            uncharged(|| drop(free));
        }
    }
}

/// `PCRE2_CONFIG_VERSION`, e.g. `"10.44 2024-06-07"`.
pub(crate) fn version() -> String {
    format!(
        "{}.{} {}",
        raw::PCRE2_MAJOR,
        raw::PCRE2_MINOR,
        raw::PCRE2_DATE
    )
}

/// `PCRE2_CONFIG_UNICODE_VERSION`, e.g. `"17.0.0"`.
pub(crate) fn unicode_version() -> String {
    raw::config::UNICODE_VERSION.to_string()
}

/// `pcre2_get_error_message()` of the engine for a compile or match error
/// code: what [`crate::error::error_message`]'s test compares with.
#[cfg(test)]
pub(crate) fn error_message(code: i32) -> Vec<u8> {
    raw::error_message(code).unwrap_or("").as_bytes().to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;
    use pcre2_oxide::raw::PCRE2_NO_JIT;

    /// The targets on which pcre2-oxide-jit makes native code (its list).
    const NATIVE: bool = cfg!(any(
        all(
            target_arch = "x86_64",
            any(windows, target_os = "linux", target_os = "macos")
        ),
        all(
            target_arch = "aarch64",
            any(target_os = "linux", target_os = "macos")
        )
    ));

    /// The result code and offsets of every match from the start of
    /// `subject` on, as a global search finds them, up to the first failure.
    fn all(
        code: &Code,
        subject: &[u8],
        options: u32,
        ctx: &MatchContext,
    ) -> Vec<(i32, Vec<usize>)> {
        let pairs = code.capture_count().unwrap() as usize + 1;
        let mut md = MatchData::acquire(pairs).unwrap();
        let mut out = Vec::new();
        let mut start = 0;
        while start <= subject.len() {
            let rc = md.run(code, subject, start, options, ctx);
            if rc <= 0 {
                out.push((rc, Vec::new()));
                break;
            }
            let ovector = md.ovector().to_vec();
            start = ovector[1].max(ovector[0] + 1);
            out.push((rc, ovector));
        }
        out
    }

    /// A pattern that pcre2-oxide-jit covers gets native code once its
    /// searches have looked at 64 KiB of text, and then answers as the
    /// interpreter does, under PHP's default and low limits, UTF patterns
    /// too. PHP sees a build without JIT either way.
    #[test]
    fn hot_patterns_get_native_code_with_the_interpreters_results() {
        let subject = b"<p class=x>some <b>bold</b> aaaaac TEXT words</p>\n".repeat(2048);
        let patterns: [(&[u8], u32); 7] = [
            (b"<[^>]+>", 0),
            (b"(a+)+b", 0),
            (b"(?:\\w+\\s)+", PCRE2_CASELESS),
            (b"(?<tag></?\\w+)|(\\w)(\\w*)\\b", 0),
            (b"<[^>]+>", PCRE2_UTF),
            (b"\\b\\p{L}+\\b", PCRE2_UTF | PCRE2_UCP),
            ("[^ó]+ó?".as_bytes(), PCRE2_UTF | PCRE2_CASELESS),
        ];
        let default = MatchContext::new(1_000_000, 100_000);
        for (pattern, options) in patterns {
            let code = Code::compile(pattern, options, 0, None).unwrap();
            let expected = all(&code, &subject, PCRE2_NO_JIT, &default);
            for _ in 0..3 {
                assert_eq!(all(&code, &subject, 0, &default), expected, "{pattern:?}");
            }
            assert_eq!(code.0.is_jit(), NATIVE, "{pattern:?}");
            for (match_limit, depth_limit) in [(50, 1000), (1000, 3), (100_000, 5)] {
                let ctx = MatchContext::new(match_limit, depth_limit);
                assert_eq!(
                    all(&code, &subject, 0, &ctx),
                    all(&code, &subject, PCRE2_NO_JIT, &ctx),
                    "{pattern:?} {match_limit}/{depth_limit}"
                );
            }
        }
    }

    /// What the JIT keeps for the next pattern can be freed, once; the next
    /// pattern is compiled all the same, and what was compiled stays.
    #[test]
    fn the_jits_buffers_are_freed_between_patterns() {
        let subject = b"<p class=x>some <b>bold</b> text</p>\n".repeat(4096);
        let limits = MatchContext::new(1_000_000, 100_000);
        crate::release_jit_buffers();
        let patterns: [&[u8]; 2] = [b"<[^>]+>", b"\\b[a-z]+\\b"];
        let codes = patterns.map(|pattern| {
            let code = Code::compile(pattern, 0, 0, None).unwrap();
            assert!(!crate::release_jit_buffers(), "nothing compiled yet");
            let first = all(&code, &subject, 0, &limits);
            assert_eq!(code.0.is_jit(), NATIVE, "{pattern:?}");
            assert_eq!(crate::release_jit_buffers(), NATIVE, "{pattern:?}");
            assert!(!crate::release_jit_buffers());
            (code, first)
        });
        for (code, first) in &codes {
            assert_eq!(all(code, &subject, 0, &limits), *first);
        }
    }
}
