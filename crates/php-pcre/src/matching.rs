// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! `preg_match()` / `preg_match_all()` (`php_pcre_match_impl`).
//!
//! Matching runs in two phases so that callers can account for memory
//! before any capture is copied:
//!
//! 1. [`match_one_spans`] / [`match_all_spans`] run PCRE2 and record only
//!    byte offsets (plus `MARK` names) in a [`MatchSpans`] that borrows the
//!    subject;
//! 2. [`MatchSpans::into_outcome`] materialises PHP's `$matches` array.
//!
//! [`match_one`] / [`match_all`] simply do both.

use php_runtime::ZStr;

use crate::cache::MatchConfig;
use crate::engine;
use crate::error::PregError;
use crate::exec::{match_value, off, offset_pair, pairs, populate_subpat_array, Exec};
use crate::fast::FastOutcome;
use crate::regex::Regex;
use crate::value::{Key, MatchArray, Value};
use crate::{PREG_OFFSET_CAPTURE, PREG_PATTERN_ORDER, PREG_SET_ORDER, PREG_UNMATCHED_AS_NULL};

/// Why a match call returned something other than an int.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchFailure {
    /// `ValueError`: `Argument #4 ($flags) must be a PREG_* constant`.
    InvalidFlags,
    /// `ValueError`: `Argument #5 ($offset) must be greater than -9223372036854775808`.
    InvalidOffset,
    /// The function returns `false` (see [`MatchOutcome::last_error`] / [`MatchOutcome::warning`]).
    Failed,
}

/// Everything `preg_match()` / `preg_match_all()` produce.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchOutcome {
    /// `Ok(n)` → `int(n)`; `Err(_)` → see [`MatchFailure`].
    pub result: Result<usize, MatchFailure>,
    /// New value of `$matches` when the caller passed it; `None` means PHP
    /// leaves the variable untouched (only for [`MatchFailure::InvalidOffset`]).
    /// Note that it can be partially filled even when `result` is an error.
    pub matches: Option<MatchArray>,
    /// The value to store into `preg_last_error()`, or `None` to leave it as is.
    pub last_error: Option<PregError>,
    /// An `E_WARNING` to emit (`"Get subpatterns list failed"`).
    pub warning: Option<&'static str>,
    /// PCRE2 validated the whole subject as UTF-8 (a `/u` pattern matched
    /// from offset 0 without error): the caller may now flag the string as
    /// known-valid, like PHP's `GC_ADD_FLAGS(subject, IS_STR_VALID_UTF8)`.
    pub subject_valid_utf8: bool,
}

/// Offsets of the single match of `preg_match()` kept in place in
/// [`MatchSpans`] (eight pairs: the whole match and seven groups) instead
/// of a vector: php-src reads them from its global match data, without an
/// allocation.
const INLINE_OV: usize = 16;

/// One recorded match: its ovector (`count` pairs) and `MARK`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Recorded {
    /// Index of the first offset in [`MatchSpans::ov`], or `None` when
    /// the offsets are in [`MatchSpans::ov_inline`].
    at: Option<usize>,
    /// Pairs filled by PCRE2 (highest matched group + 1).
    count: usize,
    mark: Option<Vec<u8>>,
}

/// How the matching phase ended before any array is built.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Early {
    /// Matching ran (successfully or not).
    No,
    /// `$matches` is left untouched and nothing was matched.
    Untouched,
    /// `$matches` becomes `[]` and nothing was matched.
    Empty,
}

/// The offsets-only result of a `preg_match()` / `preg_match_all()` run,
/// borrowing the subject.  Nothing proportional to the captured text has
/// been allocated yet: inspect [`MatchSpans::matches`] /
/// [`MatchSpans::captured_bytes`] (e.g. to reserve against `memory_limit`)
/// and then call [`MatchSpans::into_outcome`].
#[derive(Debug, Clone)]
pub struct MatchSpans<'s> {
    re: Regex,
    subject: &'s [u8],
    capture: bool,
    global: bool,
    order: i64,
    flags: i64,
    early: Early,
    result: Result<usize, MatchFailure>,
    last_error: Option<PregError>,
    warning: Option<&'static str>,
    subject_valid_utf8: bool,
    ov: Vec<usize>,
    /// The offsets of `single` when they fit.
    ov_inline: [usize; INLINE_OV],
    /// The match of `preg_match()` (no vector for one match).
    single: Option<Recorded>,
    /// The matches of `preg_match_all()`.
    recorded: Vec<Recorded>,
}

/// A borrowed view of one recorded match.
#[derive(Debug, Clone, Copy)]
pub struct MatchRef<'a> {
    subject: &'a [u8],
    ov: &'a [usize],
    mark: Option<&'a [u8]>,
}

impl<'a> MatchRef<'a> {
    /// A match of `subject` with PCRE2's `ov` (`count` pairs) and `mark`.
    pub(crate) fn new(subject: &'a [u8], ov: &'a [usize], mark: Option<&'a [u8]>) -> Self {
        Self { subject, ov, mark }
    }

    /// Number of groups PCRE2 reported (highest matched group + 1); later
    /// groups are unmatched.
    pub fn count(&self) -> usize {
        self.ov.len() / 2
    }

    /// `(start, end)` byte offsets of group `i`, or `None` when unmatched.
    pub fn span(&self, i: usize) -> Option<(usize, usize)> {
        let s = *self.ov.get(2 * i)?;
        if s == engine::PCRE2_UNSET {
            None
        } else {
            Some((s, self.ov[2 * i + 1]))
        }
    }

    /// The bytes of group `i`, or `None` when unmatched.
    pub fn group(&self, i: usize) -> Option<&'a [u8]> {
        self.span(i).and_then(|(s, e)| self.subject.get(s..e))
    }

    /// The `(*MARK)` name, if any.
    pub fn mark(&self) -> Option<&'a [u8]> {
        self.mark
    }
}

impl MatchSpans<'_> {
    /// What the PHP function returns (`Ok(n)` → `int(n)`).
    pub fn result(&self) -> Result<usize, MatchFailure> {
        self.result
    }

    /// The `preg_last_error()` value to store, or `None` to leave it as is.
    pub fn last_error(&self) -> Option<PregError> {
        self.last_error
    }

    /// An `E_WARNING` to emit.
    pub fn warning(&self) -> Option<&'static str> {
        self.warning
    }

    /// See [`MatchOutcome::subject_valid_utf8`].
    pub fn subject_valid_utf8(&self) -> bool {
        self.subject_valid_utf8
    }

    /// Whether the offsets of every match are recorded for a
    /// `preg_match_all()` that asked for `$matches` and ran to completion
    /// (not an invalid-flags or invalid-offset call, nor the "Get
    /// subpatterns list failed" abort): the shape
    /// [`MatchSpans::into_outcome`] builds its arrays from, which a caller
    /// may then build its own arrays from.
    pub fn is_recorded(&self) -> bool {
        self.early == Early::No && self.capture && self.warning.is_none()
    }

    /// Whether `PREG_SET_ORDER` was asked for (`preg_match_all()`).
    pub fn is_set_order(&self) -> bool {
        self.order == PREG_SET_ORDER
    }

    /// Whether some recorded match has a `(*MARK)` name.
    pub fn has_marks(&self) -> bool {
        self.matches().any(|m| m.mark().is_some())
    }

    /// The recorded matches (empty unless `capture` was requested), in order.
    pub fn matches(&self) -> impl Iterator<Item = MatchRef<'_>> + '_ {
        self.single
            .iter()
            .chain(self.recorded.iter())
            .map(|r| MatchRef {
                subject: self.subject,
                ov: self.ov_of(r),
                mark: r.mark.as_deref(),
            })
    }

    /// The offsets of `r`.
    fn ov_of(&self, r: &Recorded) -> &[usize] {
        match r.at {
            Some(at) => &self.ov[at..at + 2 * r.count],
            None => &self.ov_inline[..2 * r.count],
        }
    }

    /// Number of recorded matches.
    pub fn match_count(&self) -> usize {
        self.recorded.len() + usize::from(self.single.is_some())
    }

    /// Total length of the strings [`MatchSpans::into_outcome`] will copy:
    /// every matched group once (named keys share the value with their index
    /// key, as PHP's refcounted zvals do) plus `MARK` names.
    pub fn captured_bytes(&self) -> u64 {
        self.matches()
            .map(|m| {
                let groups: u64 = (0..m.count())
                    .filter_map(|i| m.span(i))
                    .map(|(s, e)| (e - s) as u64)
                    .sum();
                groups + m.mark().map_or(0, |k| k.len() as u64)
            })
            .sum()
    }

    /// Materialises PHP's result (`$matches` and the return value).
    #[allow(clippy::too_many_lines)]
    pub fn into_outcome(self) -> MatchOutcome {
        let mut out = MatchOutcome {
            result: self.result,
            matches: None,
            last_error: self.last_error,
            warning: self.warning,
            subject_valid_utf8: self.subject_valid_utf8,
        };
        match self.early {
            Early::Untouched => return out,
            Early::Empty => {
                out.matches = Some(MatchArray::new());
                return out;
            }
            Early::No => {}
        }
        let subject = self.subject;
        let flags = self.flags;
        let offset_capture = flags & PREG_OFFSET_CAPTURE != 0;
        let unmatched_as_null = flags & PREG_UNMATCHED_AS_NULL != 0;
        let num_subpats = self.re.capture_count() + 1;
        let names: Option<&[Option<ZStr>]> =
            (self.capture && self.re.name_count() > 0).then(|| self.re.group_names());
        let mut subpats = MatchArray::new();

        if !self.capture {
            out.matches = Some(subpats);
            return out;
        }
        let ov_of = |r: &Recorded| self.ov_of(r);

        if !self.global {
            if let Some(r) = &self.single {
                subpats = populate_subpat_array(
                    subject,
                    ov_of(r),
                    names,
                    num_subpats,
                    r.count,
                    r.mark.clone(),
                    flags,
                );
            }
        } else if self.order == PREG_PATTERN_ORDER {
            // A "Get subpatterns list failed" abort discards the sets.
            if self.warning.is_none() {
                let mut sets = vec![MatchArray::with_capacity(self.recorded.len()); num_subpats];
                let mut marks: Option<MatchArray> = None;
                for (idx, r) in self.recorded.iter().enumerate() {
                    let ov = ov_of(r);
                    for (i, set) in sets.iter_mut().enumerate() {
                        let (s, e) = if i < r.count {
                            (ov[2 * i], ov[2 * i + 1])
                        } else {
                            (engine::PCRE2_UNSET, engine::PCRE2_UNSET)
                        };
                        set.push(if offset_capture {
                            offset_pair(subject, s, e, unmatched_as_null)
                        } else {
                            match_value(subject, s, e, unmatched_as_null)
                        });
                    }
                    if let Some(mark) = &r.mark {
                        marks
                            .get_or_insert_with(MatchArray::new)
                            .set(Key::Index(off(idx)), Value::Str(mark.clone()));
                    }
                }
                for (i, set) in sets.into_iter().enumerate() {
                    if let Some(name) = names.and_then(|n| n[i].as_ref()) {
                        subpats.set(Key::Name(name.clone()), Value::Array(set.clone()));
                    }
                    subpats.push(Value::Array(set));
                }
                if let Some(marks) = marks {
                    subpats.set(Key::name(b"MARK"), Value::Array(marks));
                }
            }
        } else {
            for r in &self.recorded {
                let set = populate_subpat_array(
                    subject,
                    ov_of(r),
                    names,
                    num_subpats,
                    r.count,
                    r.mark.clone(),
                    flags,
                );
                subpats.push(Value::Array(set));
            }
        }
        out.matches = Some(subpats);
        out
    }
}

/// `preg_match($pattern, $subject, $matches, $flags, $offset)`.
///
/// `capture` says whether the PHP call passed `$matches` (it changes PHP's
/// behaviour slightly, e.g. named-group tables are only built then).
pub fn match_one(
    re: &Regex,
    cfg: &MatchConfig,
    subject: &[u8],
    capture: bool,
    flags: i64,
    offset: i64,
) -> MatchOutcome {
    match_one_spans(re, cfg, subject, capture, flags, offset).into_outcome()
}

/// `preg_match_all($pattern, $subject, $matches, $flags, $offset)`.
pub fn match_all(
    re: &Regex,
    cfg: &MatchConfig,
    subject: &[u8],
    capture: bool,
    flags: i64,
    offset: i64,
) -> MatchOutcome {
    match_all_spans(re, cfg, subject, capture, flags, offset).into_outcome()
}

/// What [`match_first`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FirstMatch<R> {
    /// What `preg_match()` returns (`Ok(n)` → `int(n)`).
    pub result: Result<usize, MatchFailure>,
    /// The value to store into `preg_last_error()`.
    pub last_error: PregError,
    /// See [`MatchOutcome::subject_valid_utf8`].
    pub subject_valid_utf8: bool,
    /// What `visit` returned; `None` when there was no match to visit.
    pub visited: Option<R>,
}

/// `preg_match()` with no flags and no offset, run without recording its
/// match: when `capture` is set, `visit` is given the match (with its
/// ovector still in the match data) instead of [`MatchSpans`] being made
/// and then read back. The result is that of [`match_one_spans`] for
/// `(capture, 0, 0)`.
///
/// `None` means the call was not handled (no match data could be made, or
/// PCRE2 reported a match that ends before it starts): run
/// [`match_one_spans`], which reports those in full.
#[inline]
pub fn match_first<R>(
    re: &Regex,
    cfg: &MatchConfig,
    subject: &[u8],
    capture: bool,
    visit: impl FnOnce(MatchRef<'_>) -> R,
) -> Option<FirstMatch<R>> {
    match_first_at(re, cfg, subject, capture, 0, visit)
}

/// [`match_first`] from `$offset`, which counts back from the end of the
/// subject when it is negative (`php_pcre_match_impl`). `$flags` other
/// than an order are the visitor's to apply; with an order the call is
/// [`match_one_spans`]'s. The result is that of [`match_one_spans`] for
/// `(capture, 0, offset)`.
///
/// `None` also for an offset of `i64::MIN` or past the end of the subject,
/// which [`match_one_spans`] reports.
pub fn match_first_at<R>(
    re: &Regex,
    cfg: &MatchConfig,
    subject: &[u8],
    capture: bool,
    offset: i64,
    visit: impl FnOnce(MatchRef<'_>) -> R,
) -> Option<FirstMatch<R>> {
    if offset == i64::MIN {
        return None;
    }
    let start = start_of(offset, subject.len())?;
    if let Some(fast) = re.fast() {
        if let FastOutcome::Done(res) = fast.try_match_first(re.is_utf(), cfg, subject, start) {
            return Some(match res {
                Ok(Some((s, e))) => {
                    let ov = [s, e];
                    let visited = capture.then(|| visit(MatchRef::new(subject, &ov, None)));
                    FirstMatch {
                        result: Ok(1),
                        last_error: PregError::NoError,
                        subject_valid_utf8: re.is_utf() && start == 0,
                        visited,
                    }
                }
                Ok(None) => FirstMatch {
                    result: Ok(0),
                    last_error: PregError::NoError,
                    subject_valid_utf8: re.is_utf() && start == 0,
                    visited: None,
                },
                Err(error) => FirstMatch {
                    result: Err(MatchFailure::Failed),
                    last_error: error,
                    subject_valid_utf8: false,
                    visited: None,
                },
            });
        }
    }
    let mut ex = Exec::new(re, cfg, subject)?;
    let count = ex.run(start, ex.first_options(start));
    let mut matched = 0usize;
    let mut error = PregError::NoError;
    let mut visited = None;
    if count >= 0 {
        matched = 1;
        let (s, e) = ex.span();
        if capture {
            if e < s {
                return None;
            }
            let n = pairs(count, re.capture_count() + 1);
            let mark = ex.mark();
            let m = MatchRef::new(subject, &ex.ov()[..2 * n], mark.as_deref());
            visited = Some(visit(m));
        } else if s == e {
            // Without `$matches` php-src still looks for a non-empty match
            // at this position, and reports a PCRE2 error from that.
            let retry = ex.retry_not_empty(e);
            if retry < 0 && retry != engine::PCRE2_ERROR_NOMATCH {
                error = PregError::from_pcre2(retry);
            }
        }
    } else if count != engine::PCRE2_ERROR_NOMATCH {
        error = PregError::from_pcre2(count);
    }
    let ok = error == PregError::NoError;
    Some(FirstMatch {
        result: if ok {
            Ok(matched)
        } else {
            Err(MatchFailure::Failed)
        },
        last_error: error,
        subject_valid_utf8: ok && re.is_utf() && start == 0,
        visited,
    })
}

/// Where a search from PHP's `$offset` starts in a subject of `len`
/// bytes: a negative offset counts back from the end, to the start at
/// most. `None` past the end (`PCRE2_ERROR_BADOFFSET`).
fn start_of(offset: i64, len: usize) -> Option<usize> {
    let start = if offset < 0 {
        usize::try_from(offset.unsigned_abs()).map_or(0, |back| len.saturating_sub(back))
    } else {
        usize::try_from(offset).unwrap_or(usize::MAX)
    };
    (start <= len).then_some(start)
}

/// The matching phase of [`match_one`]: offsets only.
pub fn match_one_spans<'s>(
    re: &Regex,
    cfg: &MatchConfig,
    subject: &'s [u8],
    capture: bool,
    flags: i64,
    offset: i64,
) -> MatchSpans<'s> {
    match_impl(re, cfg, subject, capture, false, flags, offset)
}

/// The matching phase of [`match_all`]: offsets only.
pub fn match_all_spans<'s>(
    re: &Regex,
    cfg: &MatchConfig,
    subject: &'s [u8],
    capture: bool,
    flags: i64,
    offset: i64,
) -> MatchSpans<'s> {
    match_impl(re, cfg, subject, capture, true, flags, offset)
}

/// The matching loop of a `preg_match_all()` without flags and offset:
/// appends the offsets of every match to `flat`, two for each of the
/// pattern's groups (`PCRE2_UNSET` for one that did not take part, see
/// [`flat_span`]). Returns the number of matches and the error that ended
/// them. `None` when [`match_all_spans`] has to be asked (which starts
/// over): a `(*MARK)` name, or a match that ends before it starts.
#[inline]
pub fn match_all_flat(
    re: &Regex,
    cfg: &MatchConfig,
    subject: &[u8],
    flat: &mut Vec<usize>,
) -> Option<(usize, PregError)> {
    match_all_flat_at(re, cfg, subject, 0, flat)
}

/// [`match_all_flat`] starting from PHP `$offset` (negative offsets count back
/// from the end of `subject`). Returns `None` for `i64::MIN`, an offset past
/// the end of `subject`, a `(*MARK)` match, or a match ending before its start.
pub fn match_all_flat_at(
    re: &Regex,
    cfg: &MatchConfig,
    subject: &[u8],
    offset: i64,
    flat: &mut Vec<usize>,
) -> Option<(usize, PregError)> {
    if offset == i64::MIN {
        return None;
    }
    let start = start_of(offset, subject.len())?;
    if let Some(fast) = re.fast() {
        if let FastOutcome::Done(res) =
            fast.try_match_all_flat(re.is_utf(), cfg, subject, start, flat)
        {
            return Some(res);
        }
    }
    let width = 2 * (re.capture_count() + 1);
    let mut matched = 0usize;
    let mut ex = Exec::new(re, cfg, subject)?;
    let mut pos = start;
    let mut count = ex.run(pos, ex.first_options(pos));
    loop {
        if count < 0 {
            return Some((matched, end_of_matches(count)));
        }
        loop {
            let (s, e) = ex.span();
            if e < s || ex.has_mark() {
                return None;
            }
            matched += 1;
            let n = 2 * pairs(count, width / 2);
            flat.extend_from_slice(&ex.ov()[..n]);
            if n < width {
                flat.resize(flat.len() + width - n, engine::PCRE2_UNSET);
            }
            pos = e;
            if e != s {
                break;
            }
            // After an empty match: one here that is not empty, or on by a
            // character.
            count = ex.retry_not_empty(pos);
            if count < 0 {
                if count != engine::PCRE2_ERROR_NOMATCH || pos >= subject.len() {
                    return Some((matched, end_of_matches(count)));
                }
                pos += ex.unit_length(pos);
                break;
            }
        }
        count = ex.next(pos);
    }
}

/// Zero-allocation count-only `preg_match_all($pattern, $subject)` (when
/// `$matches` is omitted, no flags, offset 0): returns `(match_count, error,
/// subject_valid_utf8)` or `None` if `MatchData` could not be acquired.
pub fn match_all_count(
    re: &Regex,
    cfg: &MatchConfig,
    subject: &[u8],
) -> Option<(usize, PregError, bool)> {
    if let Some(fast) = re.fast() {
        if let FastOutcome::Done((n, error)) =
            fast.try_match_all_count(re.is_utf(), cfg, subject, 0)
        {
            let valid_utf8 = error == PregError::NoError && re.is_utf();
            return Some((n, error, valid_utf8));
        }
    }
    let mut matched = 0usize;
    let mut ex = Exec::new(re, cfg, subject)?;
    let mut pos = 0usize;
    let mut count = ex.run(pos, ex.first_options(pos));
    loop {
        if count < 0 {
            let error = end_of_matches(count);
            let valid_utf8 = error == PregError::NoError && re.is_utf();
            return Some((matched, error, valid_utf8));
        }
        loop {
            matched += 1;
            let (s, e) = ex.span();
            pos = e;
            if e != s {
                break;
            }
            count = ex.retry_not_empty(pos);
            if count < 0 {
                if count != engine::PCRE2_ERROR_NOMATCH || pos >= subject.len() {
                    let error = end_of_matches(count);
                    let valid_utf8 = error == PregError::NoError && re.is_utf();
                    return Some((matched, error, valid_utf8));
                }
                pos += ex.unit_length(pos);
                break;
            }
        }
        count = ex.next(pos);
    }
}

/// What a negative result of PCRE2 ends the matches with.
fn end_of_matches(count: i32) -> PregError {
    if count == engine::PCRE2_ERROR_NOMATCH {
        PregError::NoError
    } else {
        PregError::from_pcre2(count)
    }
}

/// Group `i` of the match `m` ([`match_all_flat`]'s offsets of one match),
/// as [`MatchRef::span`].
#[inline]
pub fn flat_span(m: &[usize], i: usize) -> Option<(usize, usize)> {
    let s = m[2 * i];
    (s != engine::PCRE2_UNSET).then(|| (s, m[2 * i + 1]))
}

/// Port of `php_pcre_match_impl` (the matching loop; arrays are built by
/// [`MatchSpans::into_outcome`]).
#[allow(clippy::too_many_lines)]
fn match_impl<'s>(
    re: &Regex,
    cfg: &MatchConfig,
    subject: &'s [u8],
    capture: bool,
    global: bool,
    flags: i64,
    start_offset: i64,
) -> MatchSpans<'s> {
    let mut spans = MatchSpans {
        re: re.clone(),
        subject,
        capture,
        global,
        order: if global { PREG_PATTERN_ORDER } else { 0 },
        flags,
        early: Early::No,
        result: Err(MatchFailure::Failed),
        last_error: None,
        warning: None,
        subject_valid_utf8: false,
        ov: Vec::new(),
        ov_inline: [0; INLINE_OV],
        single: None,
        recorded: Vec::new(),
    };
    if start_offset == i64::MIN {
        spans.early = Early::Untouched;
        spans.result = Err(MatchFailure::InvalidOffset);
        return spans;
    }

    if flags & 0xff != 0 {
        let order = flags & 0xff;
        spans.order = order;
        if (global && !(PREG_PATTERN_ORDER..=PREG_SET_ORDER).contains(&order))
            || (!global && order != 0)
        {
            spans.early = Early::Empty;
            spans.result = Err(MatchFailure::InvalidFlags);
            return spans;
        }
    }

    let len = subject.len();
    let Some(start) = start_of(start_offset, len) else {
        spans.early = Early::Empty;
        spans.last_error = Some(PregError::Internal);
        return spans;
    };

    if let Some(fast) = re.fast() {
        if !global {
            if let FastOutcome::Done(res) = fast.try_match_first(re.is_utf(), cfg, subject, start) {
                match res {
                    Ok(Some((s, e))) => {
                        if capture {
                            spans.ov_inline[0] = s;
                            spans.ov_inline[1] = e;
                            spans.single = Some(Recorded {
                                at: None,
                                count: 1,
                                mark: None,
                            });
                        }
                        spans.result = Ok(1);
                        spans.last_error = Some(PregError::NoError);
                        spans.subject_valid_utf8 = re.is_utf() && start == 0;
                    }
                    Ok(None) => {
                        spans.result = Ok(0);
                        spans.last_error = Some(PregError::NoError);
                        spans.subject_valid_utf8 = re.is_utf() && start == 0;
                    }
                    Err(e) => {
                        spans.last_error = Some(e);
                    }
                }
                return spans;
            }
        } else if !capture {
            if let FastOutcome::Done((n, error)) =
                fast.try_match_all_count(re.is_utf(), cfg, subject, start)
            {
                spans.last_error = Some(error);
                if error == PregError::NoError {
                    spans.result = Ok(n);
                    spans.subject_valid_utf8 = re.is_utf() && start == 0;
                }
                return spans;
            }
        } else if let FastOutcome::Done((n, error)) =
            fast.try_match_all_flat(re.is_utf(), cfg, subject, start, &mut spans.ov)
        {
            if n > 0 {
                spans.recorded = (0..n)
                    .map(|i| Recorded {
                        at: Some(2 * i),
                        count: 1,
                        mark: None,
                    })
                    .collect();
            }
            spans.last_error = Some(error);
            if error == PregError::NoError {
                spans.result = Ok(n);
                spans.subject_valid_utf8 = re.is_utf() && start == 0;
            }
            return spans;
        }
    }

    let num_subpats = re.capture_count() + 1;
    let mut matched = 0usize;
    let mut error = PregError::NoError;

    let Some(mut ex) = Exec::new(re, cfg, subject) else {
        spans.early = Early::Empty;
        spans.last_error = Some(PregError::Internal);
        return spans;
    };

    let mut pos = start;
    let mut count = ex.run(pos, ex.first_options(pos));

    'outer: loop {
        if count >= 0 {
            // `matched:` label — re-entered after a successful NOTEMPTY retry.
            loop {
                matched += 1;
                if capture {
                    let (s, e) = ex.span();
                    if e < s {
                        spans.warning = Some("Get subpatterns list failed");
                        spans.last_error = Some(error);
                        spans.result = Err(MatchFailure::Failed);
                        return spans;
                    }
                    let n = pairs(count, num_subpats);
                    let ov = &ex.ov()[..2 * n];
                    if !global {
                        let at = if ov.len() <= INLINE_OV {
                            spans.ov_inline[..ov.len()].copy_from_slice(ov);
                            None
                        } else {
                            spans.ov.extend_from_slice(ov);
                            Some(0)
                        };
                        spans.single = Some(Recorded {
                            at,
                            count: n,
                            mark: ex.mark(),
                        });
                        break 'outer;
                    }
                    if spans.recorded.is_empty() {
                        // Room for the first matches, so the vectors do not
                        // regrow one doubling at a time (none for a subject
                        // without a match).
                        spans.ov.reserve(num_subpats.saturating_mul(2 * 8).min(256));
                        spans.recorded.reserve(8);
                    }
                    let at = spans.ov.len();
                    spans.ov.extend_from_slice(ov);
                    spans.recorded.push(Recorded {
                        at: Some(at),
                        count: n,
                        mark: ex.mark(),
                    });
                }

                let (s, e) = ex.span();
                pos = e;
                if pos == s {
                    count = ex.retry_not_empty(pos);
                    if count >= 0 {
                        if global {
                            continue;
                        }
                        break 'outer;
                    } else if count == engine::PCRE2_ERROR_NOMATCH {
                        if pos < len {
                            pos += ex.unit_length(pos);
                        } else {
                            break 'outer;
                        }
                    } else {
                        error = PregError::from_pcre2(count);
                        break 'outer;
                    }
                }
                break;
            }
        } else if count == engine::PCRE2_ERROR_NOMATCH {
            break;
        } else {
            error = PregError::from_pcre2(count);
            break;
        }

        if !global {
            break;
        }
        count = ex.next(pos);
    }

    spans.last_error = Some(error);
    if error == PregError::NoError {
        spans.result = Ok(matched);
        // `orig_start_offset == 0`: the offset as the search used it, so
        // a negative one that reaches back past the start counts too.
        spans.subject_valid_utf8 = re.is_utf() && start == 0;
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spans_expose_offsets_before_materialising() {
        let re = Regex::compile(b"/(a)(x)?(b)?/").unwrap();
        let cfg = MatchConfig::default();
        let spans = match_all_spans(&re, &cfg, b"za ab", true, 0, 0);
        assert_eq!(spans.result(), Ok(2));
        assert_eq!(spans.match_count(), 2);
        let ms: Vec<_> = spans.matches().collect();
        assert_eq!(ms[0].count(), 2);
        assert_eq!(ms[0].span(1), Some((1, 2)));
        assert_eq!(ms[0].group(2), None);
        assert_eq!(ms[1].count(), 4);
        assert_eq!(ms[1].group(0), Some(&b"ab"[..]));
        assert_eq!(ms[1].group(3), Some(&b"b"[..]));
        assert_eq!(spans.captured_bytes(), 1 + 1 + 2 + 1 + 1);
        let out = spans.into_outcome();
        assert_eq!(out.result, Ok(2));
        assert_eq!(out.matches.unwrap().len(), 4);
    }

    /// `preg_match()` keeps a match of up to eight pairs in place and a
    /// larger one in the vector; both read back the same.
    #[test]
    fn single_match_offsets_inline_and_heap() {
        let cfg = MatchConfig::default();
        let small = Regex::compile(b"/(b)(c)?/").unwrap();
        let spans = match_one_spans(&small, &cfg, b"abc", true, 0, 0);
        assert!(spans.ov.is_empty() && spans.recorded.is_empty());
        assert_eq!(spans.match_count(), 1);
        let m = spans.matches().next().unwrap();
        assert_eq!(
            (m.count(), m.span(0), m.span(2)),
            (3, Some((1, 3)), Some((2, 3)))
        );
        let big = Regex::compile(b"/(a)(b)(c)(d)(e)(f)(g)(h)(i)/").unwrap();
        let spans = match_one_spans(&big, &cfg, b"xabcdefghi", true, 0, 0);
        assert_eq!(spans.ov.len(), 20);
        let m = spans.matches().next().unwrap();
        assert_eq!(m.count(), 10);
        assert_eq!(m.group(9), Some(&b"i"[..]));
        assert_eq!(m.span(0), Some((1, 10)));
        let out = spans.into_outcome();
        assert_eq!(out.matches.unwrap().len(), 10);
        let spans = match_one_spans(&small, &cfg, b"zzz", true, 0, 0);
        assert_eq!((spans.result(), spans.match_count()), (Ok(0), 0));
    }

    #[test]
    fn spans_without_capture_record_nothing() {
        let re = Regex::compile(b"/a/").unwrap();
        let spans = match_all_spans(&re, &MatchConfig::default(), b"aaa", false, 0, 0);
        assert_eq!(spans.result(), Ok(3));
        assert_eq!(spans.match_count(), 0);
        assert_eq!(spans.captured_bytes(), 0);
    }

    #[test]
    fn marks_are_counted() {
        let re = Regex::compile(b"/(*MARK:xy)a/").unwrap();
        let spans = match_one_spans(&re, &MatchConfig::default(), b"a", true, 0, 0);
        assert_eq!(spans.matches().next().unwrap().mark(), Some(&b"xy"[..]));
        assert_eq!(spans.captured_bytes(), 3);
    }

    #[test]
    fn known_valid_utf8_hint() {
        let re = Regex::compile(b"/./u").unwrap();
        let s = "éa".as_bytes();
        let base = MatchConfig::default();
        let hinted = base.with_known_valid_utf8(true);
        for cfg in [base, hinted] {
            // Offset inside a character is still reported.
            let o = match_one(&re, &cfg, s, true, 0, 1);
            assert_eq!(o.last_error, Some(PregError::BadUtf8Offset));
            let o = match_one(&re, &cfg, s, true, 0, 2);
            assert_eq!(o.result, Ok(1));
            assert!(!o.subject_valid_utf8);
            let o = match_one(&re, &cfg, s, false, 0, 0);
            assert!(o.subject_valid_utf8);
            let o = match_one(&re, &cfg, s, false, 0, 3);
            assert_eq!(o.result, Ok(0));
        }
        let o = match_one(&re, &base, b"\xff", false, 0, 0);
        assert_eq!(o.last_error, Some(PregError::BadUtf8));
        assert!(!o.subject_valid_utf8);
        let o = match_one(&Regex::compile(b"/./").unwrap(), &base, b"a", false, 0, 0);
        assert!(!o.subject_valid_utf8);
    }

    /// The groups of a match as `(start, end)` spans.
    fn spans_of(m: &MatchRef<'_>) -> Vec<Option<(usize, usize)>> {
        (0..m.count()).map(|i| m.span(i)).collect()
    }

    /// [`match_first_at`] gives what [`match_one_spans`] gives, from every
    /// kind of offset, and leaves to it the offsets it does not take.
    #[test]
    fn first_match_from_an_offset_is_the_general_one() {
        let cfg = MatchConfig::default();
        let cases: [(&[u8], &[u8]); 6] = [
            (b"/\\G\\w/u", b"ab c"),
            (b"/(a)(x)?(b)?/", b"za ab"),
            (b"/x*/", b"axx"),
            (b"/./u", "\u{e9}a".as_bytes()),
            (b"/(?<=a)b/", b"ab"),
            (b"/(*MARK:m)c/", b"abc"),
        ];
        for (pattern, subject) in cases {
            let re = Regex::compile(pattern).unwrap();
            let len = i64::try_from(subject.len()).unwrap();
            for offset in [0, 1, 2, -1, -2, -len, -len - 5, len, len + 1, i64::MIN] {
                for capture in [false, true] {
                    let what = format!("{} at {offset}", String::from_utf8_lossy(pattern));
                    let spans = match_one_spans(&re, &cfg, subject, capture, 0, offset);
                    let first = match_first_at(&re, &cfg, subject, capture, offset, |m| {
                        (spans_of(&m), m.mark().map(<[u8]>::to_vec))
                    });
                    let Some(first) = first else {
                        assert!(offset == i64::MIN || offset > len, "{what}");
                        continue;
                    };
                    assert_eq!(first.result, spans.result(), "{what}");
                    assert_eq!(Some(first.last_error), spans.last_error(), "{what}");
                    assert_eq!(
                        first.subject_valid_utf8,
                        spans.subject_valid_utf8(),
                        "{what}"
                    );
                    let recorded = spans
                        .matches()
                        .next()
                        .map(|m| (spans_of(&m), m.mark().map(<[u8]>::to_vec)));
                    assert_eq!(first.visited, recorded, "{what}");
                }
            }
        }
    }

    /// A negative offset that reaches back past the start searches the
    /// whole subject, which php-src then flags valid UTF-8: its
    /// `orig_start_offset` is the offset the search used.
    #[test]
    fn a_negative_offset_to_the_start_checks_the_whole_subject() {
        let re = Regex::compile(b"/a/u").unwrap();
        let cfg = MatchConfig::default();
        for offset in [0, -3, -100] {
            assert!(match_one(&re, &cfg, b"abc", true, 0, offset).subject_valid_utf8);
            let first = match_first_at(&re, &cfg, b"abc", true, offset, |_| ()).unwrap();
            assert!(first.subject_valid_utf8);
        }
        assert!(!match_one(&re, &cfg, b"abc", true, 0, -2).subject_valid_utf8);
        let first = match_first_at(&re, &cfg, b"abc", true, -2, |_| ()).unwrap();
        assert!(!first.subject_valid_utf8);
    }
}
