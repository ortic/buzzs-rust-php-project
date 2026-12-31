// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Per-request `ext/pcre` state (`PCRE_G`): the compiled-pattern cache, the
//! `pcre.*` INI settings and `preg_last_error()`.
//!
//! The VM is single-threaded, so the state lives in a thread-local
//! [`Pcre`]. It is only ever borrowed for the duration of a single
//! `php-pcre` call — never across a call back into the VM — so user
//! callbacks may freely re-enter the `preg_*` functions.

use std::cell::{Cell, RefCell};
use std::ops::{Deref, DerefMut};

use php_pcre::{MatchConfig, Pcre, PregError, Regex};
use php_runtime::ZStr;
use php_vm::ext::VmResult;
use php_vm::Vm;

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::new());
}

/// The places of [`State::handles`]. A page of an application searches with
/// 100 to 200 patterns.
const HANDLES: usize = 256;

/// Maximum pooled capacity for `flat` offset buffers (in `usize` elements).
const MAX_FLAT_CAP: usize = 1 << 14;
/// Maximum pooled capacity for `replace_head` and `split_spans` buffers.
const MAX_BUF_CAP: usize = 1 << 16;

/// The request's [`Pcre`], its compiled-pattern handle cache, INI staleness
/// flag, and reusable scratch buffers — consolidated into a single TLS cell
/// so hot-path `preg_*` calls pay only one TLS access.
pub(crate) struct State {
    pcre: Pcre,
    /// Whether the `pcre.*` INI values must be re-read (set by the
    /// on-modify handlers and at request boundaries).
    config_stale: bool,
    /// The literal patterns of the request ([`ZStr::is_permanent`]: their
    /// word stands for them) and what they compiled to, each at the place
    /// its word gives, the last one to come there. A search with one reads
    /// neither its bytes nor its hash nor the cache's table. What it holds
    /// counts as in use in the cache, which so keeps it: the entry here is
    /// never the last holder. Emptied between requests, as a restart of
    /// opcache gives the places of its strings to others there.
    handles: [Option<(ZStr, Regex)>; HANDLES],
    /// The last interned pattern [`compile`] found in the cache under the C
    /// locale, by its string handle, and what it found.
    last: Option<(ZStr, Regex, MatchConfig)>,
    /// Reusable offset buffer for `preg_match_all()`.
    flat: Vec<usize>,
    /// Reusable head buffer for `preg_replace()` (in a `Cell` so
    /// `replace_split_with` can borrow `&Cell<Vec<u8>>` alongside `&Regex`).
    replace_head: Cell<Vec<u8>>,
    /// Reusable span buffer for `preg_split()`.
    split_spans: Vec<(usize, usize)>,
}

impl Deref for State {
    type Target = Pcre;

    #[inline]
    fn deref(&self) -> &Pcre {
        &self.pcre
    }
}

impl DerefMut for State {
    #[inline]
    fn deref_mut(&mut self) -> &mut Pcre {
        &mut self.pcre
    }
}

/// Looks up `pattern` in `handles` or `pcre` via disjoint field borrows.
#[inline(always)]
#[allow(clippy::inline_always)] // a compare on the way of every search
fn lookup_regex<'a>(
    pcre: &'a Pcre,
    handles: &'a mut [Option<(ZStr, Regex)>; HANDLES],
    pattern: &ZStr,
) -> Option<&'a Regex> {
    let slot = State::place(pattern);
    if !matches!(&handles[slot], Some((p, _)) if ZStr::ptr_eq(p, pattern)) {
        if !pattern.is_permanent() {
            return pcre.cached_ref(pattern.as_bytes(), pattern.hash_value());
        }
        learn_into(pcre, &mut handles[slot], pattern)?;
    }
    handles[slot].as_ref().map(|(_, re)| re)
}

/// Puts a permanent `pattern` that is in the cache at its handle slot.
#[cold]
#[inline(never)]
fn learn_into(pcre: &Pcre, slot: &mut Option<(ZStr, Regex)>, pattern: &ZStr) -> Option<()> {
    let re = pcre.cached(pattern.as_bytes(), pattern.hash_value())?;
    *slot = Some((pattern.clone(), re));
    Some(())
}

impl State {
    fn new() -> State {
        State {
            pcre: Pcre::new(),
            config_stale: true,
            handles: [const { None }; HANDLES],
            last: None,
            flat: Vec::new(),
            replace_head: Cell::new(Vec::new()),
            split_spans: Vec::new(),
        }
    }

    /// Whether the `pcre.*` INI values must be re-read before running.
    #[inline]
    pub(crate) fn is_config_stale(&self) -> bool {
        self.config_stale
    }

    /// The place of `pattern` in [`Self::handles`].
    #[inline]
    #[allow(clippy::cast_possible_truncation)] // eight bits
    fn place(pattern: &ZStr) -> usize {
        const { assert!(HANDLES == 1 << 8) };
        let word = pattern.identity().0 as u64;
        (word.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 56) as usize
    }

    /// Empties [`Self::handles`].
    fn forget_handles(&mut self) {
        self.handles.fill_with(|| None);
    }

    /// Whether `pattern` is at its place in [`Self::handles`].
    #[inline]
    fn knows(&self, pattern: &ZStr) -> bool {
        matches!(&self.handles[Self::place(pattern)], Some((p, _)) if ZStr::ptr_eq(p, pattern))
    }

    /// The compiled form of `pattern` when it is in the cache under the C
    /// locale ([`Pcre::cached_ref`]).
    #[inline(always)]
    #[allow(clippy::inline_always)] // a compare on the way of every search
    pub(crate) fn regex_of(&mut self, pattern: &ZStr) -> Option<&Regex> {
        lookup_regex(&self.pcre, &mut self.handles, pattern)
    }

    /// Disjoint borrow of `(&Regex, &mut Vec<usize>, MatchConfig)` for
    /// `preg_match_all()` in place.
    #[inline]
    pub(crate) fn regex_and_flat(
        &mut self,
        pattern: &ZStr,
    ) -> Option<(&Regex, &mut Vec<usize>, MatchConfig)> {
        let cfg = self.pcre.config();
        let re = lookup_regex(&self.pcre, &mut self.handles, pattern)?;
        self.flat.clear();
        Some((re, &mut self.flat, cfg))
    }

    /// Trims `flat` if a runaway result grew it past [`MAX_FLAT_CAP`].
    #[inline]
    pub(crate) fn trim_flat(&mut self) {
        if self.flat.capacity() > MAX_FLAT_CAP {
            self.flat = Vec::new();
        }
    }

    /// Disjoint borrow of `(&Regex, &Cell<Vec<u8>>, MatchConfig)` for
    /// `preg_replace()` in place.
    #[inline]
    pub(crate) fn regex_and_replace_head(
        &mut self,
        pattern: &ZStr,
    ) -> Option<(&Regex, &Cell<Vec<u8>>, MatchConfig)> {
        let cfg = self.pcre.config();
        let re = lookup_regex(&self.pcre, &mut self.handles, pattern)?;
        Some((re, &self.replace_head, cfg))
    }

    /// Disjoint borrow of `(&Regex, &mut Vec<(usize, usize)>, MatchConfig)`
    /// for `preg_split()` in place.
    #[inline]
    #[allow(clippy::type_complexity)]
    pub(crate) fn regex_and_split_spans(
        &mut self,
        pattern: &ZStr,
    ) -> Option<(&Regex, &mut Vec<(usize, usize)>, MatchConfig)> {
        let cfg = self.pcre.config();
        let re = lookup_regex(&self.pcre, &mut self.handles, pattern)?;
        self.split_spans.clear();
        Some((re, &mut self.split_spans, cfg))
    }

    /// Trims `split_spans` if a runaway result grew it past [`MAX_BUF_CAP`].
    #[inline]
    pub(crate) fn trim_split_spans(&mut self) {
        if self.split_spans.capacity() > MAX_BUF_CAP {
            self.split_spans = Vec::new();
        }
    }
}

/// Takes the pooled `replace_head` buffer for a framed `preg_replace()` call.
pub(crate) fn take_replace_head() -> Vec<u8> {
    STATE
        .try_with(|s| {
            s.try_borrow_mut()
                .map_or_else(|_| Vec::new(), |p| p.replace_head.take())
        })
        .unwrap_or_default()
}

/// Returns a `replace_head` buffer to the pool unless it grew past [`MAX_BUF_CAP`].
pub(crate) fn put_replace_head(buf: Vec<u8>) {
    if buf.capacity() <= MAX_BUF_CAP {
        let _ = STATE.try_with(|s| {
            if let Ok(p) = s.try_borrow_mut() {
                p.replace_head.set(buf);
            }
        });
    }
}

/// Takes the pooled `split_spans` buffer for a framed `preg_split()` call.
pub(crate) fn take_split_spans() -> Vec<(usize, usize)> {
    STATE
        .try_with(|s| {
            s.try_borrow_mut()
                .map_or_else(|_| Vec::new(), |mut p| std::mem::take(&mut p.split_spans))
        })
        .unwrap_or_default()
}

/// Returns a `split_spans` buffer to the pool unless it grew past [`MAX_BUF_CAP`].
pub(crate) fn put_split_spans(buf: Vec<(usize, usize)>) {
    if buf.capacity() <= MAX_BUF_CAP {
        let _ = STATE.try_with(|s| {
            if let Ok(mut p) = s.try_borrow_mut() {
                p.split_spans = buf;
            }
        });
    }
}

/// Whether `s` is known to be valid UTF-8: the string's
/// `IS_STR_VALID_UTF8` flag (`is_known_valid_utf8()`; the start-offset
/// check is php-pcre's).
pub(crate) fn known_valid_utf8(s: &ZStr) -> bool {
    s.is_valid_utf8()
}

/// Records that a `/u` match validated the whole subject
/// (`MatchOutcome::subject_valid_utf8`: no error, offset 0), as
/// `php_pcre_match_impl` adds `IS_STR_VALID_UTF8` to it; interned subjects
/// are left alone (`!ZSTR_IS_INTERNED`).
pub(crate) fn remember_valid_utf8(s: &ZStr) {
    if !s.is_interned() {
        s.mark_valid_utf8();
    }
}

/// The match configuration for `subject`, carrying the UTF-8 validity hint.
pub(crate) fn config_for(subject: &ZStr) -> MatchConfig {
    with(|p| p.config()).with_known_valid_utf8(known_valid_utf8(subject))
}

/// Marks the cached `pcre.*` settings stale (INI on-modify, request
/// start and end) and forgets the handles of patterns.
pub(crate) fn invalidate_config() {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        s.config_stale = true;
        s.last = None;
        s.forget_handles();
    });
}

/// Runs `f` with the request's [`Pcre`] state.
pub(crate) fn with<R>(f: impl FnOnce(&mut Pcre) -> R) -> R {
    STATE.with(|s| f(&mut s.borrow_mut().pcre))
}

/// The request's [`Pcre`] cell; `None` once the thread-local is gone.
///
/// Its address leaves `try_with` so that what the callers do with it (a
/// whole `preg_*` call) runs in their own frame: with the call inside the
/// closure, the closure became a function of its own, about 35
/// instructions per call for its frame.
#[inline(always)]
#[allow(clippy::inline_always)] // an address and a state check, in its callers
fn state_cell() -> Option<&'static RefCell<State>> {
    let cell = STATE.try_with(std::ptr::from_ref).ok()?;
    // SAFETY: `try_with` just found the thread-local alive. It is only
    // destroyed when the thread ends, after every call running on it has
    // returned, and a `&RefCell` cannot leave the thread; the callers use
    // the reference within their own call and keep nothing of it.
    Some(unsafe { &*cell })
}

/// Runs `f` with the request's [`Pcre`] borrowed for writing; `None` when
/// it is borrowed already (or the thread-local is gone). `f` must not call
/// back into [`with`] or the setters here.
#[inline(always)]
#[allow(clippy::inline_always)] // `f` is a whole `preg_*` call: it runs in its caller's frame
pub(crate) fn try_with_mut<R>(f: impl FnOnce(&mut State) -> R) -> Option<R> {
    let mut p = state_cell()?.try_borrow_mut().ok()?;
    Some(f(&mut p))
}

/// Stores the value `preg_last_error()` returns.
pub(crate) fn set_last_error(e: PregError) {
    with(|p| p.set_last_error(e));
}

/// The current `preg_last_error()` value.
pub(crate) fn last_error() -> PregError {
    with(|p| p.last_error())
}

/// `RSHUTDOWN`: resets the request's state; the compiled patterns stay
/// for the next request, as php-src's `PCRE_G(pcre_cache)` does. What the
/// JIT needed to compile some of them does not.
pub(crate) fn reset() {
    if php_pcre::release_jit_buffers() {
        php_memlimit::note_large_freed();
    }
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        s.pcre.end_request();
        s.config_stale = true;
        s.last = None;
        s.forget_handles();
    });
}

/// Re-reads the `pcre.*` INI settings when they changed and returns the
/// match configuration to use.
pub(crate) fn sync_config(vm: &Vm) -> MatchConfig {
    let cached = STATE.with(|s| {
        let mut s = s.borrow_mut();
        if s.config_stale {
            s.config_stale = false;
            None
        } else {
            Some(s.pcre.config())
        }
    });
    if let Some(cfg) = cached {
        return cfg;
    }
    let backtrack = vm.ini_long("pcre.backtrack_limit");
    let recursion = vm.ini_long("pcre.recursion_limit");
    with(|p| {
        p.set_backtrack_limit(backtrack);
        p.set_recursion_limit(recursion);
        p.config()
    })
}

/// The `LC_CTYPE` locale when it is not the C locale (`BG(ctype_string)`),
/// as the last `setlocale()` left it.
pub(crate) fn ctype_locale() -> Option<Vec<u8>> {
    php_support::fmt::locale::ctype_name()
}

/// Whether `LC_CTYPE` is the C locale, i.e. [`ctype_locale`] is `None`.
/// Cached in `php_support::fmt::locale` and refreshed on every PHP
/// `setlocale()` call and request shutdown so `preg_*` avoids querying
/// the C library on every call.
#[inline]
pub(crate) fn ctype_is_c() -> bool {
    php_support::fmt::locale::ctype_is_c()
}

/// Whether `pattern` is compiled and in the cache (a pattern that compiles
/// compiles under any ctype locale, which changes only the character
/// tables), with no stale `pcre.*` values, so that a `preg_match()` or
/// `preg_replace()` of it reports nothing: the VM's
/// [`php_vm::ext::PregLeafFn`], which lets the tape call those two without
/// a frame (their handler then compiles as always, under the locale). A
/// first use or a changed setting is left to the framed call, which
/// compiles and warns as before.
pub(crate) fn leaf_cached(pattern: &ZStr) -> bool {
    // One borrow of `STATE`: checks `config_stale`, the handle cache, and the
    // hash cache without copying the compiled pattern.
    STATE
        .try_with(|s| {
            s.try_borrow().is_ok_and(|p| {
                !p.config_stale
                    && (p.knows(pattern) || p.is_cached(pattern.as_bytes(), pattern.hash_value()))
            })
        })
        .unwrap_or(false)
}

/// Result of a single-borrow lookup in [`STATE`] for [`compile`] /
/// [`compile_and_config`].
enum CacheProbe {
    Hit(Regex, MatchConfig),
    Miss,
    Stale,
}

/// Looks up `pattern` in `STATE` under the C locale in a single TLS borrow.
#[inline]
fn probe_c_cache(pattern: &ZStr) -> CacheProbe {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        if s.config_stale {
            return CacheProbe::Stale;
        }
        if let Some((p, re, cfg)) = &s.last {
            if ZStr::ptr_eq(p, pattern) {
                return CacheProbe::Hit(re.clone(), *cfg);
            }
        }
        let bytes = pattern.as_bytes();
        let hash = pattern.hash_value();
        let Some(re) = s.pcre.cached(bytes, hash) else {
            return CacheProbe::Miss;
        };
        let cfg = s.pcre.config();
        // (An interned pattern only, a literal its code holds anyway:
        // a built one kept alive here would show in `memory_get_usage()`.)
        if pattern.is_interned() {
            s.last = Some((pattern.clone(), re.clone(), cfg));
        }
        CacheProbe::Hit(re, cfg)
    })
}

/// `pcre_get_compiled_regex_cache()`: compiles `pattern` (or fetches it
/// from the cache), emitting PHP's warnings. `Ok(None)` means the pattern
/// is invalid; the warning was emitted and `preg_last_error()` set.
pub(crate) fn compile(vm: &mut Vm, pattern: &ZStr) -> VmResult<Option<Regex>> {
    if ctype_is_c() {
        match probe_c_cache(pattern) {
            CacheProbe::Hit(re, _) => return Ok(Some(re)),
            CacheProbe::Miss => return compile_slow(vm, pattern.as_bytes(), None),
            CacheProbe::Stale => {
                sync_config(vm);
                if let CacheProbe::Hit(re, _) = probe_c_cache(pattern) {
                    return Ok(Some(re));
                }
                return compile_slow(vm, pattern.as_bytes(), None);
            }
        }
    }
    sync_config(vm);
    compile_slow(vm, pattern.as_bytes(), ctype_locale().as_deref())
}

/// [`compile`] paired with the match config for `subject`, avoiding a second
/// TLS borrow of `STATE` on every `preg_match` / `preg_match_all` call.
pub(crate) fn compile_and_config(
    vm: &mut Vm,
    pattern: &ZStr,
    subject: &ZStr,
) -> VmResult<Option<(Regex, MatchConfig)>> {
    let utf_known = known_valid_utf8(subject);
    if ctype_is_c() {
        match probe_c_cache(pattern) {
            CacheProbe::Hit(re, cfg) => {
                return Ok(Some((re, cfg.with_known_valid_utf8(utf_known))));
            }
            CacheProbe::Miss => {
                return Ok(
                    compile_slow(vm, pattern.as_bytes(), None)?.map(|re| (re, config_for(subject)))
                );
            }
            CacheProbe::Stale => {
                sync_config(vm);
                if let CacheProbe::Hit(re, cfg) = probe_c_cache(pattern) {
                    return Ok(Some((re, cfg.with_known_valid_utf8(utf_known))));
                }
                return Ok(
                    compile_slow(vm, pattern.as_bytes(), None)?.map(|re| (re, config_for(subject)))
                );
            }
        }
    }
    sync_config(vm);
    Ok(
        compile_slow(vm, pattern.as_bytes(), ctype_locale().as_deref())?
            .map(|re| (re, config_for(subject))),
    )
}

/// [`compile`] past a cache hit: compiles (under the locale's key when
/// one is set), emitting the warnings.
#[inline(never)]
fn compile_slow(vm: &mut Vm, pattern: &[u8], locale: Option<&[u8]>) -> VmResult<Option<Regex>> {
    // The cache outlives the request (`pemalloc` in php-src): what a
    // compilation keeps is not part of `memory_get_usage()`.
    let (result, warnings) = with(|p| {
        let r = php_memlimit::cached(|| p.compile_with_locale(pattern, locale));
        (r, p.take_warnings())
    });
    for w in warnings {
        vm.php_warning(&php_runtime::message::text(&w))?;
    }
    match result {
        Ok(re) => Ok(Some(re)),
        Err(e) => {
            vm.php_warning(&php_runtime::message::text(&e.message()))?;
            // A user error handler may have run preg_* in between.
            set_last_error(e.last_error());
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[allow(unused_imports)]
    use php_runtime::{KeyOwned, KeyRef, Kind, KindMut, Owned};

    /// The hint is the subject's own `IS_STR_VALID_UTF8` flag: any size,
    /// any number of subjects, shared by every handle, kept across
    /// requests' pcre state, never on interned strings.
    #[test]
    fn valid_utf8_hint_is_the_string_flag() {
        reset();
        let big = ZStr::from(vec![b'a'; 64 * 1024]);
        // (Past 7 bytes: a shorter string is kept in its handle and answers
        // from its bytes.)
        let small = ZStr::from("abcdefghij");
        let same_bytes = ZStr::from("abcdefghij");
        assert!(!known_valid_utf8(&big));
        remember_valid_utf8(&big);
        remember_valid_utf8(&small);
        assert!(known_valid_utf8(&big) && known_valid_utf8(&small));
        assert!(known_valid_utf8(&big.clone()));
        assert!(
            !known_valid_utf8(&same_bytes),
            "a flag, not a content cache"
        );
        assert_eq!(big.refcount(), 1, "no handle is kept");
        // An interned string keeps the flag it was built with.
        let interned = ZStr::intern(b"interned subject");
        let built = known_valid_utf8(&interned);
        remember_valid_utf8(&interned);
        assert_eq!(known_valid_utf8(&interned), built);
        reset();
        assert!(known_valid_utf8(&small));
        // A flagged string loses the flag when it changes in place.
        let mut grown = small;
        grown.append(b"\xff");
        assert!(!known_valid_utf8(&grown));
    }

    /// A permanent pattern is found by its handle until the request ends,
    /// also after another one took its place, and stays in the cache; a
    /// counted one is never kept.
    #[test]
    fn patterns_are_found_by_their_handles() {
        reset();
        STATE.with(|s| s.borrow_mut().config_stale = false);
        let (first, counted) = (
            ZStr::intern_permanent(b"/handle (a+)/"),
            ZStr::from("/handle (b+)/"),
        );
        for pattern in [&first, &counted] {
            assert!(!leaf_cached(pattern));
            assert!(try_with_mut(|p| p.regex_of(pattern).is_none()).unwrap());
            with(|p| p.compile(pattern.as_bytes())).unwrap();
            assert!(leaf_cached(pattern));
        }
        let of = |pattern: &ZStr| try_with_mut(|p| p.regex_of(pattern).cloned()).unwrap();
        let cached = |pattern: &ZStr| with(|p| p.cached(pattern.as_bytes(), pattern.hash_value()));
        for _ in 0..2 {
            for pattern in [&first, &counted] {
                let (found, there) = (of(pattern).unwrap(), cached(pattern).unwrap());
                assert!(Regex::ptr_eq(&found, &there));
            }
        }
        assert!(try_with_mut(|p| p.knows(&first) && !p.knows(&counted)).unwrap());
        assert_eq!(counted.refcount(), 1, "no handle is kept");
        // Enough other patterns to take every place, and to clean the cache.
        let others: Vec<ZStr> = (0..5000)
            .map(|i| ZStr::intern_permanent(format!("/handle {i}/").as_bytes()))
            .collect();
        for pattern in &others {
            with(|p| p.compile(pattern.as_bytes())).unwrap();
            assert!(Regex::ptr_eq(
                &of(pattern).unwrap(),
                &cached(pattern).unwrap()
            ));
        }
        assert!(try_with_mut(|p| !p.knows(&first)).unwrap());
        for pattern in &others {
            // One that the cache dropped is not found, any other is its own.
            match (of(pattern), cached(pattern)) {
                (Some(found), Some(there)) => assert!(Regex::ptr_eq(&found, &there)),
                (found, there) => assert!(found.is_none() && there.is_none()),
            }
        }
        reset();
        assert!(try_with_mut(|p| p.handles.iter().all(Option::is_none)).unwrap());
    }

    #[test]
    fn last_error_round_trip() {
        reset();
        assert_eq!(last_error(), PregError::NoError);
        set_last_error(PregError::BadUtf8);
        assert_eq!(last_error(), PregError::BadUtf8);
        reset();
        assert_eq!(last_error(), PregError::NoError);
    }

    /// The in-place `preg_match()`/`preg_match_all()` declines what it
    /// must leave to the framed call, and otherwise stores what the
    /// framed call would.
    #[test]
    fn match_in_place_declines_or_stores() {
        use php_runtime::{Value, ZArray};
        reset();
        STATE.with(|s| s.borrow_mut().config_stale = false);
        let pattern = ZStr::from("/a(b+)c/");
        let subject = ZStr::from("xxabbbcyy");
        let mut slot = Value::UNDEF;
        // Not compiled yet: the framed call compiles it.
        assert!(
            crate::functions::match_in_place(&pattern, &subject, false, 0, 0, &mut slot).is_none()
        );
        assert!(slot.is_undef());
        with(|p| p.compile(b"/a(b+)c/")).unwrap();
        slot = Value::Array(ZArray::from_list_sized(1, [Value::Int(1)]));
        let r = crate::functions::match_in_place(&pattern, &subject, false, 0, 0, &mut slot);
        assert_eq!(r.as_ref().and_then(Value::as_int), Some(1));
        let Kind::Array(m) = slot.kind() else {
            panic!("no array");
        };
        assert_eq!(m.len(), 2);
        assert!(
            matches!(m.get_int(1).map(Value::kind), Some(Kind::Str(s)) if s.as_bytes() == b"bbb")
        );
        let r =
            crate::functions::match_in_place(&pattern, &ZStr::from("zzz"), false, 0, 0, &mut slot);
        assert!(r.as_ref().and_then(Value::as_int) == Some(0), "{r:?}");
        assert!(matches!(slot.kind(), Kind::Array(m) if m.is_empty()));
        let r = crate::functions::match_in_place(&pattern, &subject, true, 0, 0, &mut slot);
        assert_eq!(r.as_ref().and_then(Value::as_int), Some(1));
        let Kind::Array(m) = slot.kind() else {
            panic!("no array");
        };
        assert!(matches!(m.get_int(1).map(Value::kind), Some(Kind::Array(g)) if g.len() == 1));
        reset();
    }

    /// Named groups: the name key comes just before its numeric key; the
    /// replace and split hooks answer a compiled pattern and nothing else.
    #[test]
    fn in_place_named_replace_split() {
        use php_runtime::Value;
        reset();
        STATE.with(|s| s.borrow_mut().config_stale = false);
        let pattern = ZStr::from("/(?<x>a)(b)/");
        let subject = ZStr::from("zab");
        with(|p| p.compile(b"/(?<x>a)(b)/")).unwrap();
        let mut slot = Value::UNDEF;
        let found = crate::functions::match_in_place(&pattern, &subject, false, 0, 0, &mut slot);
        assert_eq!(found.as_ref().and_then(Value::as_int), Some(1));
        let Kind::Array(m) = slot.kind() else {
            panic!("no array");
        };
        assert_eq!(m.len(), 4);
        assert!(
            matches!(m.get_str("x").map(Value::kind), Some(Kind::Str(s)) if s.as_bytes() == b"a")
        );

        let comma = ZStr::from("/,+/");
        let (list, dash) = (ZStr::from("a,,b"), ZStr::from("-"));
        assert!(crate::functions::replace_in_place(&comma, &dash, &list, -1).is_none());
        assert!(crate::functions::split_in_place(&comma, &list, -1, 0).is_none());
        with(|p| p.compile(b"/,+/")).unwrap();
        let replaced = crate::functions::replace_in_place(&comma, &dash, &list, -1);
        assert!(
            matches!(replaced.map(Value::into_owned), Some(Owned::Str(s)) if s.as_bytes() == b"a-b")
        );
        let pieces = crate::functions::split_in_place(&comma, &list, -1, 0);
        assert!(matches!(pieces.map(Value::into_owned), Some(Owned::Array(l)) if l.len() == 2));
        reset();
    }
}
