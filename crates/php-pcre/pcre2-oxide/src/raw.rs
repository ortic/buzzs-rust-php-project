//! The interface of the C library in safe Rust.
//!
//! Each function here is a function of `pcre2.h` without the `pcre2_` prefix,
//! and `pcre2_match` is [`match_pattern`]. The constants keep their names from
//! `pcre2.h`. The documentation of PCRE2 describes the behaviour.
//!
//! The 16-bit and 32-bit libraries, contexts of their own, callouts, the DFA
//! matcher, serialization and pattern conversion are only here.
//!
//! The items hidden from this documentation serve the C interface and the test
//! driver of the port and are outside semantic versioning.
//!
//! # Examples
//!
//! A match and its groups, as in a program that uses `pcre2.h`.
//!
//! ```
//! use pcre2_oxide::raw::{compile, match_pattern, MatchData, PCRE2_CASELESS};
//!
//! let code = compile(br"(\w+)@(\w+)\.com".as_slice(), PCRE2_CASELESS, None).unwrap();
//! let mut match_data = MatchData::from_pattern(&code);
//! let subject = b"Mail ANNA@example.com today";
//! let rc = match_pattern(&code, subject, 0, 0, &mut match_data, None);
//! assert_eq!(rc, 3);
//! let ovector = match_data.ovector();
//! assert_eq!(&subject[ovector[0]..ovector[1]], b"ANNA@example.com");
//! assert_eq!(&subject[ovector[2]..ovector[3]], b"ANNA");
//! ```
//!
//! A compilation error has the code and the offset of the original.
//!
//! ```
//! use pcre2_oxide::raw::{compile, get_error_message};
//!
//! let error = compile(b"a(b".as_slice(), 0, None).unwrap_err();
//! assert_eq!(error.offset, 3);
//! let mut buffer = [0u8; 120];
//! let length = get_error_message(error.code, &mut buffer);
//! assert_eq!(&buffer[..length as usize], b"missing closing parenthesis");
//! ```
//!
//! Every match replaced, with a reference to a group.
//!
//! ```
//! use pcre2_oxide::raw::{compile, substitute, PCRE2_SUBSTITUTE_GLOBAL};
//!
//! let code = compile(br"(\d+)".as_slice(), 0, None).unwrap();
//! let mut buffer = [0u8; 64];
//! let mut length = 0;
//! let rc = substitute(
//!     &code,
//!     b"1 and 22",
//!     0,
//!     PCRE2_SUBSTITUTE_GLOBAL,
//!     None,
//!     None,
//!     b"<$1>",
//!     &mut buffer,
//!     &mut length,
//! );
//! assert_eq!(rc, 2);
//! assert_eq!(&buffer[..length], b"<1> and <22>");
//! ```

pub use crate::code_unit::CodeUnit;
pub use crate::compile::{compile, compile_in, make_native_within, Code, CompileError, Compiled};
pub use crate::consts::*;
pub use crate::context::{CompileContext, ConvertContext, GuardFn, MatchContext, StackGuard};
pub use crate::convert::{pattern_convert, ConvertError};
pub use crate::dfa_match::dfa_match;
pub use crate::error::{error_message, get_error_message};
pub use crate::match_data::MatchData;
pub use crate::match_next::next_match;
pub use crate::pattern_info::{
    callout_enumerate, pattern_info, CalloutEnumerateBlock, PatternInfo,
};
pub use crate::r#match::callout::{Callout, CalloutBlock, CalloutFn, OffsetVector};
pub use crate::r#match::match_pattern;
pub use crate::r#match::work::{Interrupt, InterruptFn};
pub use crate::serialize::{serialize_decode, serialize_encode, serialize_get_number_of_codes};
pub use crate::substitute::{
    substitute, CaseCalloutFn, CaseText, SubstituteCallout, SubstituteCalloutBlock,
    SubstituteCalloutFn, SubstituteCaseCallout,
};
pub use crate::substring::{
    substring_copy_byname, substring_copy_bynumber, substring_get_byname, substring_get_bynumber,
    substring_length_byname, substring_length_bynumber, substring_list_bytes, substring_list_get,
    substring_list_ref, substring_nametable_scan, substring_number_from_name, substring_ref_byname,
    substring_ref_bynumber,
};
pub use crate::tables::{maketables, Tables};

#[doc(hidden)]
pub use crate::compile::compile_parts;
#[doc(hidden)]
pub use crate::context::{CompileParts, MatchSettings};
#[doc(hidden)]
pub use crate::convert::{pattern_convert_into, pattern_convert_length};
#[doc(hidden)]
pub use crate::dfa_match::dfa_match_in;
#[doc(hidden)]
pub use crate::r#match::match_direct_in;
#[doc(hidden)]
pub use crate::r#match::match_in;
#[doc(hidden)]
pub use crate::r#match::DirectSearch;
#[doc(hidden)]
pub use crate::serialize::serialize_decode_in;
#[doc(hidden)]
pub use crate::substitute::{substitute_live, LiveContext};

/// Major version of the PCRE2 release that the port follows.
pub const PCRE2_MAJOR: u32 = 10;

/// Minor version of the PCRE2 release that the port follows.
// php-pcre: the parser is at 10.44, which is what php-src master bundles, so
// the version is 10.44's for `(?(VERSION...)` and PCRE_VERSION.
pub const PCRE2_MINOR: u32 = 44;

/// The date of the PCRE2 release that the port follows.
pub const PCRE2_DATE: &str = "2024-06-07";

/// The build-time settings of the library, which `pcre2_config()` reports.
pub mod config {
    pub use crate::config::*;
}

/// The memory functions of a caller, `pcre2_memctl` of the original.
pub mod memory {
    pub use crate::memory::Heap;
    // The memory of a caller, which the C interface implements. Not part of
    // the API and outside semver.
    #[doc(hidden)]
    pub use crate::memory::{Block, Chain, HeapBlock, HeapChain, Memory, LINK_BYTES};
}

/// The block that a match fills in.
pub mod match_data {
    pub use crate::match_data::MatchData;
    // The parts of a match that the C interface and pcre2test read. Not
    // part of the API and outside semver.
    #[doc(hidden)]
    pub use crate::match_data::{
        mark_name, Frames, InternalBlocks, Outcome, Results, Word, WORD_BYTES,
    };
}

/// The POSIX interface, `pcre2posix.h` of the original.
pub mod posix {
    pub use crate::posix::*;
}

#[doc(hidden)]
pub mod reader {
    pub use crate::reader::*;
}

#[doc(hidden)]
pub mod internal {
    pub use crate::internal::*;
}

#[doc(hidden)]
pub mod code_check {
    pub use crate::code_check::*;
}
