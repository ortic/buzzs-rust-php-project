// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! `unumf_*` — skeleton-based number formatting (ICU's `NumberFormatter`).

use std::ffi::{c_char, c_int, c_void};
use std::sync::OnceLock;

use crate::error::UErrorCode;
use crate::ffi::{self, len32, UFormattedNumber, UNumberFormatter, UParseError};

/// Owned `UNumberFormatter*`.
#[derive(Debug)]
pub struct SkeletonFormatter(*mut UNumberFormatter);

// SAFETY: the handle may move between threads; it is never shared.
unsafe impl Send for SkeletonFormatter {}

/// `UNumberFormatterData::kMagic` ("NFR").
const FORMATTER_MAGIC: u32 = 0x4E46_5200;

/// The storage of an `icu::UnicodeString` (`UNISTR_OBJECT_SIZE`).  It holds no
/// pointer into itself, so moving it is fine.
#[repr(C)]
struct UnicodeString([u64; 8]);

/// The C++ functions `toSkeleton()` needs: ICU's C API does not export the
/// skeleton.  They are looked up by name, as libicui18n is loaded lazily.
struct SkeletonApi {
    to_skeleton: unsafe extern "C" fn(*const c_void, *mut UErrorCode) -> UnicodeString,
    terminated: unsafe extern "C" fn(*mut UnicodeString) -> *const u16,
    destroy: unsafe extern "C" fn(*mut UnicodeString),
}

/// `RTLD_LAZY`.
const RTLD_LAZY: c_int = 1;

extern "C" {
    fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
}

static SKELETON_API: OnceLock<Option<SkeletonApi>> = OnceLock::new();

impl SkeletonApi {
    fn load() -> Option<Self> {
        let major = env!("PHP_INTL_ICU_MAJOR");
        let ns = format!("icu_{major}");
        let ns = format!("{}{ns}", ns.len());
        let symbol = |lib: &str, name: String| {
            let lib = ffi::cstring(&format!("lib{lib}.so.{major}"));
            let name = ffi::cstring(&name);
            // SAFETY: both are NUL-terminated; the library is loaded already
            // and stays so.
            let p = unsafe {
                let handle = dlopen(lib.as_ptr(), RTLD_LAZY);
                if handle.is_null() {
                    return None;
                }
                dlsym(handle, name.as_ptr())
            };
            (!p.is_null()).then_some(p)
        };
        let to_skeleton = symbol(
            "icui18n",
            format!(
                "_ZNK{ns}6number23NumberFormatterSettingsINS0_24LocalizedNumberFormatterEE\
                 10toSkeletonER10UErrorCode"
            ),
        )?;
        let terminated = symbol(
            "icuuc",
            format!("_ZN{ns}13UnicodeString19getTerminatedBufferEv"),
        )?;
        let destroy = symbol("icuuc", format!("_ZN{ns}13UnicodeStringD1Ev"))?;
        // SAFETY: the mangled names give these signatures; a C++ member takes
        // `this` first, and a class with a destructor is returned in memory,
        // as a C struct of 64 bytes is.
        unsafe {
            Some(Self {
                to_skeleton: std::mem::transmute::<
                    *mut c_void,
                    unsafe extern "C" fn(*const c_void, *mut UErrorCode) -> UnicodeString,
                >(to_skeleton),
                terminated: std::mem::transmute::<
                    *mut c_void,
                    unsafe extern "C" fn(*mut UnicodeString) -> *const u16,
                >(terminated),
                destroy: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*mut UnicodeString)>(
                    destroy,
                ),
            })
        }
    }
}

/// Owned `UFormattedNumber*`.
struct Result_(*mut UFormattedNumber);

impl Drop for Result_ {
    fn drop(&mut self) {
        // SAFETY: owned handle, closed once.
        unsafe { ffi::unumf_closeResult(self.0) }
    }
}

impl SkeletonFormatter {
    /// `unumf_openForSkeletonAndLocaleWithError()`.
    pub fn open(skeleton: &[u16], locale: &str) -> Result<Self, (UErrorCode, UParseError)> {
        let l = ffi::cstring(locale);
        let mut st = UErrorCode::ZERO;
        let mut pe = UParseError::default();
        // SAFETY: skeleton is a live slice; l NUL-terminated.
        let p = unsafe {
            ffi::unumf_openForSkeletonAndLocaleWithError(
                skeleton.as_ptr(),
                len32(skeleton),
                l.as_ptr(),
                &mut pe,
                &mut st,
            )
        };
        if st.is_failure() || p.is_null() {
            if !p.is_null() {
                // SAFETY: closed once.
                unsafe { ffi::unumf_close(p) };
            }
            return Err((
                if st.is_failure() {
                    st
                } else {
                    UErrorCode::MEMORY_ALLOCATION_ERROR
                },
                pe,
            ));
        }
        Ok(Self(p))
    }

    /// `icu::number::LocalizedNumberFormatter::toSkeleton()`.
    pub fn to_skeleton(&self) -> Result<Vec<u16>, UErrorCode> {
        let api = SKELETON_API
            .get_or_init(SkeletonApi::load)
            .as_ref()
            .ok_or(UErrorCode::UNSUPPORTED_ERROR)?;
        // SAFETY: a UNumberFormatter starts with its magic number.
        if unsafe { self.0.cast::<u32>().read() } != FORMATTER_MAGIC {
            return Err(UErrorCode::UNSUPPORTED_ERROR);
        }
        let mut st = UErrorCode::ZERO;
        // SAFETY: the magic number was checked, so the C++ formatter follows
        // it, aligned to a pointer; api holds the functions of the loaded ICU.
        let mut text = unsafe {
            (api.to_skeleton)(self.0.cast::<u8>().add(size_of::<usize>()).cast(), &mut st)
        };
        let units = st.check().and_then(|()| {
            // SAFETY: text is a live UnicodeString.
            let p = unsafe { (api.terminated)(&mut text) };
            if p.is_null() {
                return Err(UErrorCode::MEMORY_ALLOCATION_ERROR);
            }
            let mut len = 0;
            // SAFETY: p points to NUL-terminated units owned by text.
            while unsafe { *p.add(len) } != 0 {
                len += 1;
            }
            // SAFETY: as above.
            Ok(unsafe { std::slice::from_raw_parts(p, len) }.to_vec())
        });
        // SAFETY: text was constructed by to_skeleton and is destroyed once.
        unsafe { (api.destroy)(&mut text) };
        units
    }

    fn run(f: impl FnOnce(*mut UFormattedNumber, &mut UErrorCode)) -> Result<Vec<u16>, UErrorCode> {
        let mut st = UErrorCode::ZERO;
        // SAFETY: no preconditions; ownership is taken by Result_.
        let r = Result_(unsafe { ffi::unumf_openResult(&mut st) });
        st.check()?;
        f(r.0, &mut st);
        st.check()?;
        // SAFETY: r.0 is a live result; buffer contract handled by fill_u16.
        ffi::fill_u16(|b, c, s| unsafe { ffi::unumf_resultToString(r.0, b, c, s) })
    }

    /// `unumf_formatDouble()`.
    pub fn format_f64(&self, v: f64) -> Result<Vec<u16>, UErrorCode> {
        // SAFETY: self.0 and the result are live.
        Self::run(|r, st| unsafe { ffi::unumf_formatDouble(self.0, v, r, st) })
    }

    /// `unumf_formatInt()`.
    pub fn format_i64(&self, v: i64) -> Result<Vec<u16>, UErrorCode> {
        // SAFETY: self.0 and the result are live.
        Self::run(|r, st| unsafe { ffi::unumf_formatInt(self.0, v, r, st) })
    }

    /// `unumf_formatDecimal()`.
    pub fn format_decimal(&self, v: &[u8]) -> Result<Vec<u16>, UErrorCode> {
        // SAFETY: self.0 and the result are live; v is passed with its
        // explicit length.
        Self::run(|r, st| unsafe {
            ffi::unumf_formatDecimal(self.0, v.as_ptr().cast(), len32(v), r, st);
        })
    }
}

impl Drop for SkeletonFormatter {
    fn drop(&mut self) {
        // SAFETY: owned handle, closed once.
        unsafe { ffi::unumf_close(self.0) }
    }
}

/// Copy the text of a `UFormattedValue*` (`ufmtval_getString()`).
///
/// # Safety
/// `v` must be a live formatted value (or null with `st` failing).
unsafe fn formatted_value_string(
    v: *const ffi::UFormattedValue,
    st: &mut UErrorCode,
) -> Result<Vec<u16>, UErrorCode> {
    st.check()?;
    let mut len = 0;
    // SAFETY: v is live per the contract.
    let p = unsafe { ffi::ufmtval_getString(v, &mut len, st) };
    st.check()?;
    if p.is_null() {
        return Ok(Vec::new());
    }
    let n = usize::try_from(len).unwrap_or(0);
    // SAFETY: ICU returns a buffer of `len` UChars that lives as long as
    // the formatted value.
    Ok(unsafe { std::slice::from_raw_parts(p, n) }.to_vec())
}

/// A range endpoint for [`RangeFormatter::format`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RangeValue {
    /// `Formattable::setInt64`
    Int(i64),
    /// `Formattable::setDouble`
    Float(f64),
}

/// Owned `UNumberRangeFormatter*`.
#[derive(Debug)]
pub struct RangeFormatter(*mut ffi::UNumberRangeFormatter);

// SAFETY: the handle may move between threads; it is never shared.
unsafe impl Send for RangeFormatter {}

impl Drop for RangeFormatter {
    fn drop(&mut self) {
        // SAFETY: owned handle, closed once.
        unsafe { ffi::unumrf_close(self.0) }
    }
}

struct RangeResult(*mut ffi::UFormattedNumberRange);

impl Drop for RangeResult {
    fn drop(&mut self) {
        // SAFETY: owned handle, closed once.
        unsafe { ffi::unumrf_closeResult(self.0) }
    }
}

impl RangeFormatter {
    /// `unumrf_openForSkeletonWithCollapseAndIdentityFallback()`.
    pub fn open(
        skeleton: &[u16],
        collapse: i32,
        identity_fallback: i32,
        locale: &str,
    ) -> Result<Self, UErrorCode> {
        let l = ffi::cstring(locale);
        let mut st = UErrorCode::ZERO;
        let mut pe = UParseError::default();
        // SAFETY: skeleton is a live slice; l is NUL-terminated.
        let p = unsafe {
            ffi::unumrf_openForSkeletonWithCollapseAndIdentityFallback(
                skeleton.as_ptr(),
                len32(skeleton),
                collapse,
                identity_fallback,
                l.as_ptr(),
                &mut pe,
                &mut st,
            )
        };
        if p.is_null() {
            return Err(if st.is_failure() {
                st
            } else {
                UErrorCode::MEMORY_ALLOCATION_ERROR
            });
        }
        let out = Self(p);
        st.check()?;
        Ok(out)
    }

    /// `formatFormattableRange()`: two doubles go through
    /// `unumrf_formatDoubleRange`; otherwise both endpoints are passed as
    /// exact decimal strings (keeping full `int64` precision; a double's
    /// shortest round-trip representation is what `Formattable` uses).
    /// An int and a float are never "equal before rounding", as with
    /// `Formattable::operator==`.
    #[allow(clippy::many_single_char_names)]
    pub fn format(&self, a: RangeValue, b: RangeValue) -> Result<Vec<u16>, UErrorCode> {
        let mut st = UErrorCode::ZERO;
        // SAFETY: no preconditions; ownership is taken by RangeResult.
        let r = RangeResult(unsafe { ffi::unumrf_openResult(&mut st) });
        st.check()?;
        let as_f64 = |v: RangeValue| match v {
            #[allow(clippy::cast_precision_loss)]
            RangeValue::Int(i) => i as f64,
            RangeValue::Float(f) => f,
        };
        let non_finite = |v: RangeValue| matches!(v, RangeValue::Float(f) if !f.is_finite());
        match (a, b) {
            (RangeValue::Float(_), RangeValue::Float(_)) => {}
            _ if non_finite(a) || non_finite(b) => {}
            _ => {
                let dec = |v: RangeValue| match v {
                    RangeValue::Int(i) => i.to_string(),
                    RangeValue::Float(f) => format!("{f}"),
                };
                let (x, y) = (dec(a), dec(b));
                // `Formattable::operator==` (same type and value) decides
                // the identity fallback; the C API compares the string
                // pointers, so equal endpoints share one buffer.
                let same = matches!((a, b), (RangeValue::Int(p), RangeValue::Int(q)) if p == q);
                let y: &str = if same { &x } else { &y };
                // SAFETY: x/y are live and passed with explicit lengths.
                unsafe {
                    ffi::unumrf_formatDecimalRange(
                        self.0,
                        x.as_ptr().cast(),
                        len32(x.as_bytes()),
                        y.as_ptr().cast(),
                        len32(y.as_bytes()),
                        r.0,
                        &mut st,
                    );
                    let v = ffi::unumrf_resultAsValue(r.0, &mut st);
                    return formatted_value_string(v, &mut st);
                }
            }
        }
        // SAFETY: self.0 and r.0 are live.
        unsafe {
            ffi::unumrf_formatDoubleRange(self.0, as_f64(a), as_f64(b), r.0, &mut st);
            let v = ffi::unumrf_resultAsValue(r.0, &mut st);
            formatted_value_string(v, &mut st)
        }
    }
}
