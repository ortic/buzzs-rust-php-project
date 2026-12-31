//! Compilation of a pattern. After pcre2_compile.c.

mod anchor;
pub(crate) mod byte_view;
mod cgroup;
mod class;
mod class_ranges;
mod eclass;
mod errors;
pub(crate) mod escape;
mod generate;
mod lookbehind;
#[cfg(test)]
mod memory_tests;
mod meta;
mod parse;
mod parse_assert;
mod parse_class;
mod parse_cond;
mod parse_memory;
mod parse_name;
mod parse_ref;
mod parse_ucp;
mod parse_verb;
mod repeat;
#[cfg(test)]
mod test_support;

use self::byte_view::ByteView;
use self::errors::*;
use self::generate::{compile_work_size, max_pattern_size, Generator};
use self::parse_memory::{
    parsed_size_needed, NameList, ParseMemory, Parsed, GROUPINFO_DEFAULT_SIZE,
    NAMED_GROUP_LIST_SIZE, PARSED_PATTERN_DEFAULT_SIZE, SHORT_PARSED_PATTERN_SIZE,
};
use crate::code_unit::CodeUnit;
use crate::consts::*;
use crate::context::{CompileContext, CompileParts, GuardFn};
use crate::find_bracket::{find_bracket, find_recurse};
use crate::internal::{
    CBITS_OFFSET, CTYPES_OFFSET, FCC_OFFSET, MAGIC_NUMBER, MAX_UTF_CODE_POINT, OP_BRA, OP_END,
    PCRE2_BSR_SET, PCRE2_DEREF_TABLES, PCRE2_FIRSTCASELESS, PCRE2_FIRSTMAPSET, PCRE2_FIRSTSET,
    PCRE2_HASACCEPT, PCRE2_LASTCASELESS, PCRE2_LASTSET, PCRE2_MATCH_EMPTY, PCRE2_NE_ATST_SET,
    PCRE2_NL_SET, PCRE2_NOJIT, PCRE2_NOTEMPTY_SET, PCRE2_OPTIM_AUTO_POSSESS,
    PCRE2_OPTIM_DOTSTAR_ANCHOR, PCRE2_OPTIM_START_OPTIMIZE, PCRE2_STARTLINE, TABLES_LENGTH,
};
use crate::memory::{Block, Heap, Memory};
use crate::newline::Newline;
use crate::r#match::native::{Hot, NativeCode};
use crate::r#match::Plan;
use crate::reader;
use crate::tables::{Tables, DEFAULT_TABLES};
use crate::ucd::ucd_othercase;
use std::sync::{Arc, OnceLock};

/// The option bits that are allowed together with `PCRE2_LITERAL`.
const PUBLIC_LITERAL_COMPILE_OPTIONS: u32 = PCRE2_ANCHORED
    | PCRE2_AUTO_CALLOUT
    | PCRE2_CASELESS
    | PCRE2_ENDANCHORED
    | PCRE2_FIRSTLINE
    | PCRE2_LITERAL
    | PCRE2_MATCH_INVALID_UTF
    | PCRE2_NO_START_OPTIMIZE
    | PCRE2_NO_UTF_CHECK
    | PCRE2_USE_OFFSET_LIMIT
    | PCRE2_UTF;

/// The option bits that `compile` accepts.
const PUBLIC_COMPILE_OPTIONS: u32 = PUBLIC_LITERAL_COMPILE_OPTIONS
    | PCRE2_ALLOW_EMPTY_CLASS
    | PCRE2_ALT_BSUX
    | PCRE2_ALT_CIRCUMFLEX
    | PCRE2_ALT_VERBNAMES
    | PCRE2_DOLLAR_ENDONLY
    | PCRE2_DOTALL
    | PCRE2_DUPNAMES
    | PCRE2_EXTENDED
    | PCRE2_EXTENDED_MORE
    | PCRE2_MATCH_UNSET_BACKREF
    | PCRE2_MULTILINE
    | PCRE2_NEVER_BACKSLASH_C
    | PCRE2_NEVER_UCP
    | PCRE2_NEVER_UTF
    | PCRE2_NO_AUTO_CAPTURE
    | PCRE2_NO_AUTO_POSSESS
    | PCRE2_NO_DOTSTAR_ANCHOR
    | PCRE2_UCP
    | PCRE2_UNGREEDY
    | PCRE2_ALT_EXTENDED_CLASS;

/// The extra option bits that are allowed together with `PCRE2_LITERAL`.
const PUBLIC_LITERAL_COMPILE_EXTRA_OPTIONS: u32 = PCRE2_EXTRA_MATCH_LINE
    | PCRE2_EXTRA_MATCH_WORD
    | PCRE2_EXTRA_CASELESS_RESTRICT
    | PCRE2_EXTRA_TURKISH_CASING;

/// The extra option bits that a compile context may have.
const PUBLIC_COMPILE_EXTRA_OPTIONS: u32 = PUBLIC_LITERAL_COMPILE_EXTRA_OPTIONS
    | PCRE2_EXTRA_ALLOW_SURROGATE_ESCAPES
    | PCRE2_EXTRA_BAD_ESCAPE_IS_LITERAL
    | PCRE2_EXTRA_ESCAPED_CR_IS_LF
    | PCRE2_EXTRA_ALT_BSUX
    | PCRE2_EXTRA_ALLOW_LOOKAROUND_BSK
    | PCRE2_EXTRA_ASCII_BSD
    | PCRE2_EXTRA_ASCII_BSS
    | PCRE2_EXTRA_ASCII_BSW
    | PCRE2_EXTRA_ASCII_POSIX
    | PCRE2_EXTRA_ASCII_DIGIT
    | PCRE2_EXTRA_PYTHON_OCTAL
    | PCRE2_EXTRA_NO_BS0
    | PCRE2_EXTRA_NEVER_CALLOUT;

/// What a pattern-start item such as `(*UTF)` or `(*LIMIT_MATCH=nnnn)`
/// sets. The values of the `PSO_` enumeration of the original.
#[derive(Debug, Clone, Copy)]
enum Pso {
    /// An option bit.
    Opt(u32),
    /// An extra option bit.
    // php-pcre: unused, as the items that set extra options are not in
    // 10.44.
    #[allow(dead_code)]
    Xopt(u32),
    /// A flag bit.
    Flg(u32),
    /// A newline convention.
    Nl(u32),
    /// A `\R` convention.
    Bsr(u32),
    /// A number for the heap limit follows.
    LimitHeap,
    /// A number for the match limit follows.
    LimitMatch,
    /// A number for the depth limit follows.
    LimitDepth,
    /// An optimization to switch off.
    Optmz(u32),
}

/// `pso_list` of the original. Each name is what follows `(*`. The first
/// entry of the original, the item for UTF with the width of the library
/// in its name, is `utf_item`.
const PSO_LIST: &[(&[u8], Pso)] = &[
    (b"UTF)", Pso::Opt(PCRE2_UTF)),
    (b"UCP)", Pso::Opt(PCRE2_UCP)),
    (b"NOTEMPTY)", Pso::Flg(PCRE2_NOTEMPTY_SET)),
    (b"NOTEMPTY_ATSTART)", Pso::Flg(PCRE2_NE_ATST_SET)),
    (b"NO_AUTO_POSSESS)", Pso::Optmz(PCRE2_OPTIM_AUTO_POSSESS)),
    (
        b"NO_DOTSTAR_ANCHOR)",
        Pso::Optmz(PCRE2_OPTIM_DOTSTAR_ANCHOR),
    ),
    (b"NO_JIT)", Pso::Flg(PCRE2_NOJIT)),
    (b"NO_START_OPT)", Pso::Optmz(PCRE2_OPTIM_START_OPTIMIZE)),
    // php-pcre: 10.44 has no (*CASELESS_RESTRICT) or (*TURKISH_CASING);
    // they are unknown verbs there.
    (b"LIMIT_HEAP=", Pso::LimitHeap),
    (b"LIMIT_MATCH=", Pso::LimitMatch),
    (b"LIMIT_DEPTH=", Pso::LimitDepth),
    (b"LIMIT_RECURSION=", Pso::LimitDepth),
    (b"CR)", Pso::Nl(PCRE2_NEWLINE_CR)),
    (b"LF)", Pso::Nl(PCRE2_NEWLINE_LF)),
    (b"CRLF)", Pso::Nl(PCRE2_NEWLINE_CRLF)),
    (b"ANY)", Pso::Nl(PCRE2_NEWLINE_ANY)),
    (b"NUL)", Pso::Nl(PCRE2_NEWLINE_NUL)),
    (b"ANYCRLF)", Pso::Nl(PCRE2_NEWLINE_ANYCRLF)),
    (b"BSR_ANYCRLF)", Pso::Bsr(PCRE2_BSR_ANYCRLF)),
    (b"BSR_UNICODE)", Pso::Bsr(PCRE2_BSR_UNICODE)),
];

/// Why a pattern was not compiled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompileError {
    /// The error number, one of the `PCRE2_ERROR_` values. It is positive
    /// except for the errors of a pattern that is no valid UTF string.
    pub code: i32,
    /// The offset in the pattern at which the error was found.
    pub offset: usize,
}

impl CompileError {
    fn new(code: i32, offset: usize) -> Self {
        CompileError { code, offset }
    }
}

/// php-pcre: runs what makes a pattern's native code in one of its searches.
static NATIVE_WITHIN: OnceLock<fn(&mut dyn FnMut())> = OnceLock::new();

/// php-pcre: has `within` called with what makes the native code of a pattern
/// that became hot. It is made in a search, but lasts as long as the pattern:
/// an allocator that keeps the two apart learns of it here.
#[doc(hidden)]
pub fn make_native_within(within: fn(&mut dyn FnMut())) {
    let _ = NATIVE_WITHIN.set(within);
}

/// A compiled pattern, of 8-bit code units unless `U` says otherwise, in
/// one block of the memory functions `M`. The block is the one of the
/// original. It has room for `pcre2_real_code` and then the table of names,
/// the lists of characters and the code, which `RealCode` shows to the code
/// that reads a pattern.
///
/// The fields of `pcre2_real_code` stand beside the block. A block of code
/// units has no place for values of other types without unsafe code. Its
/// first 152 bytes stay zero and are the place of the header for a caller
/// that keeps one there, as the C interface does.
pub struct Code<U: CodeUnit = u8, M: Memory = Heap> {
    pub(crate) header: Header,
    pub(crate) tables: PatternTables<M>,
    block: M::Block<U>,
    /// The memory functions of the block, which a copy takes its own from.
    memory: M,
    layout: Layout,
    /// The native code of the pattern, which a match runs in place of the
    /// engine of the frames where it covers the match.
    native: OnceLock<NativeCode>,
    /// The native code that the pattern gets once it is hot.
    hot: OnceLock<Hot<U>>,
    /// php-pcre: what a match works out from the pattern alone, worked out
    /// at its first match.
    plan: OnceLock<Plan>,
}

// A pattern in the memory of Rust can go to another thread and be shared
// between threads, as a compiled pattern of the original can.
const _: () = {
    const fn shared<T: Send + Sync>() {}
    shared::<Code<u8>>();
    shared::<Code<u16>>();
    shared::<Code<u32>>();
};

/// The character tables of a pattern. They are the ones of the compile
/// context, or a block of the memory functions of the pattern that a copy
/// with tables or a set of deserialized patterns has. Such a block has room
/// for the count of its patterns after the tables, like the one of the
/// original, which counts with `PCRE2_DEREF_TABLES` (pcre2_compile.c,
/// pcre2_code_copy_with_tables). Here the count is the one of the `Arc`.
pub(crate) enum PatternTables<M: Memory> {
    Given(Tables),
    Own(Arc<M::Block<u8>>),
}

/// The size of a block of tables with the count of its patterns, which is
/// a `PCRE2_SIZE`. The port takes it as 8 bytes, as in the header of a
/// pattern.
pub(crate) const TABLES_BLOCK_SIZE: usize = TABLES_LENGTH + 8;

impl<M: Memory> PatternTables<M> {
    /// A block of the memory functions with a copy of `tables`, when there
    /// is memory for it.
    pub(crate) fn own(tables: &[u8; TABLES_LENGTH], memory: &M) -> Option<Self> {
        let mut block = memory.block::<u8>(TABLES_BLOCK_SIZE)?;
        block
            .extend(TABLES_LENGTH)
            .get_mut(..TABLES_LENGTH)?
            .copy_from_slice(tables);
        Some(PatternTables::Own(Arc::new(block)))
    }
}

impl<M: Memory> Clone for PatternTables<M> {
    fn clone(&self) -> Self {
        match self {
            PatternTables::Given(tables) => PatternTables::Given(tables.clone()),
            PatternTables::Own(block) => PatternTables::Own(Arc::clone(block)),
        }
    }
}

impl<M: Memory> std::ops::Deref for PatternTables<M> {
    type Target = [u8; TABLES_LENGTH];

    fn deref(&self) -> &Self::Target {
        match self {
            PatternTables::Given(tables) => tables,
            // A block is made with the tables in it.
            PatternTables::Own(block) => block.ready().first_chunk().unwrap_or(&DEFAULT_TABLES),
        }
    }
}

/// Where the parts of the block of a pattern end, in code units. The table
/// of names starts after the room for `pcre2_real_code`, the lists of
/// characters with their padding follow it, and the code follows them.
#[derive(Debug, Clone, Copy)]
struct Layout {
    names_end: usize,
    code_start: usize,
    code_end: usize,
}

impl Layout {
    /// The layout that a header describes, when it is one of a block of
    /// `units` code units.
    fn of<U: CodeUnit>(header: &Header, units: usize) -> Option<Layout> {
        let unit = unit_bytes::<U>();
        let code_start = usize::try_from(header.code_start).ok()?;
        let blocksize = usize::try_from(header.blocksize).ok()?;
        if code_start % unit != 0 || blocksize % unit != 0 {
            return None;
        }
        let names = usize::from(header.name_count) * usize::from(header.name_entry_size);
        let layout = Layout {
            names_end: REAL_CODE_SIZE / unit + names,
            code_start: code_start / unit,
            code_end: blocksize / unit,
        };
        (layout.names_end <= layout.code_start
            && layout.code_start <= layout.code_end
            && layout.code_end <= units)
            .then_some(layout)
    }
}

/// The count of bytes in a code unit.
pub(crate) const fn unit_bytes<U: CodeUnit>() -> usize {
    U::WIDTH as usize / 8
}

impl<U: CodeUnit, M: Memory> Code<U, M> {
    /// A pattern in a block whose parts are in place, when the header
    /// describes parts that the block has.
    pub(crate) fn in_block(
        header: Header,
        tables: PatternTables<M>,
        block: M::Block<U>,
        memory: &M,
    ) -> Option<Self> {
        let layout = Layout::of::<U>(&header, block.ready().len())?;
        Some(Code {
            header,
            tables,
            block,
            memory: memory.clone(),
            layout,
            native: OnceLock::new(),
            hot: OnceLock::new(),
            plan: OnceLock::new(),
        })
    }

    /// The address of the code, which tells a compiled pattern from every
    /// other one, also from a copy of it. The original compares the
    /// pointers to two patterns.
    #[doc(hidden)]
    pub fn id(&self) -> usize {
        self.real_code().id()
    }

    /// The memory functions of the pattern, `memctl` of the original, which
    /// a substitution without a match context takes its memory from.
    pub fn memory(&self) -> &M {
        &self.memory
    }

    /// `pcre2_code_copy()`. A copy of the pattern in a block of its size
    /// from the memory functions of the pattern, which shares the character
    /// tables. Nothing comes back without memory.
    pub fn copy(&self) -> Option<Self> {
        let source = self.block.ready().get(..self.layout.code_end)?;
        let mut block = self.memory.block::<U>(source.len() * unit_bytes::<U>())?;
        block
            .extend(source.len())
            .get_mut(..source.len())?
            .copy_from_slice(source);
        Some(Code {
            header: self.header,
            tables: self.tables.clone(),
            block,
            memory: self.memory.clone(),
            layout: self.layout,
            native: OnceLock::new(),
            hot: OnceLock::new(),
            plan: OnceLock::new(),
        })
    }

    /// `copy_with_tables()` with the memory functions of the pattern.
    /// Nothing comes back without memory.
    pub fn try_copy_with_tables(&self) -> Option<Self> {
        let mut copy = self.copy()?;
        copy.tables = PatternTables::own(&copy.tables, &self.memory)?;
        copy.header.flags |= PCRE2_DEREF_TABLES;
        Some(copy)
    }

    /// Lets the pattern match in subjects with invalid UTF, as
    /// `pcre2_jit_compile()` with `PCRE2_JIT_INVALID_UTF` does in the
    /// original, also without JIT.
    #[doc(hidden)]
    pub fn allow_invalid_utf(&mut self) {
        self.header.overall_options |= PCRE2_MATCH_INVALID_UTF;
        self.native = OnceLock::new();
    }

    /// Gives the pattern native code, made from its program, which
    /// `pcre2_jit_compile()` does in the original. A pattern keeps the
    /// first native code that it gets, and a copy has none, as with JIT
    /// code of the original. Returns whether the pattern has this code.
    #[doc(hidden)]
    pub fn set_native(&self, mut native: NativeCode) -> bool {
        let re = self.real_code();
        if !native.fits(&re) {
            return false;
        }
        native.plan(re);
        // Code that runs only on the direct way would never run.
        if native.needs_direct() && native.direct().is_none() {
            return false;
        }
        self.native.set(native).is_ok()
    }

    /// Promises the pattern native code from `make` for when its searches
    /// have looked at `limit` code units. A copy has no promise. Returns
    /// whether the pattern has this promise.
    #[doc(hidden)]
    pub fn set_hot(&self, make: fn(RealCode<'_, U>) -> Option<NativeCode>, limit: usize) -> bool {
        self.hot.set(Hot::new(make, limit)).is_ok()
    }

    /// Counts a search that looked at `len` code units and gives the
    /// pattern the code that it was promised once it is hot, for the
    /// searches after it. Out of line, as even the check for a promise
    /// inlined into the matcher slows down its loops. A call costs a search
    /// about 16 instructions.
    #[inline(never)]
    fn warm(&self, len: usize) {
        let Some(hot) = self.hot.get() else {
            return;
        };
        if hot.add(len) {
            let mut make = || {
                if let Some(native) = hot.make(self.real_code()) {
                    self.set_native(native);
                }
            };
            match NATIVE_WITHIN.get() {
                Some(within) => within(&mut make),
                None => make(),
            }
        }
    }

    /// Whether the pattern has native code.
    #[doc(hidden)]
    pub fn has_native(&self) -> bool {
        self.native.get().is_some()
    }

    /// The contents of the compiled pattern, for the code that reads it.
    #[doc(hidden)]
    #[inline]
    pub fn real_code(&self) -> RealCode<'_, U> {
        // The block is cut at the end of each part, from the last part on.
        // That is one comparison for a part, which every call of a matcher
        // pays.
        let units = self.block.ready();
        let layout = self.layout;
        let (rest, _) = units.split_at_checked(layout.code_end).unwrap_or_default();
        let (rest, code) = rest.split_at_checked(layout.code_start).unwrap_or_default();
        let (rest, char_lists) = rest.split_at_checked(layout.names_end).unwrap_or_default();
        RealCode {
            header: &self.header,
            tables: &self.tables,
            name_table: rest
                .get(REAL_CODE_SIZE / unit_bytes::<U>()..)
                .unwrap_or_default(),
            char_lists,
            code,
        }
    }

    /// The fields of the header, for the test driver, which sets flags in a
    /// compiled pattern as the one of the original does.
    #[doc(hidden)]
    pub fn header_mut(&mut self) -> &mut Header {
        // A change of the header may leave the native code and the plan
        // behind.
        self.native = OnceLock::new();
        self.plan = OnceLock::new();
        &mut self.header
    }

    /// The header and the block of the pattern, for a caller that keeps
    /// the header in the block.
    #[doc(hidden)]
    pub fn into_parts(self) -> (Header, M::Block<U>) {
        (self.header, self.block)
    }
}

/// Ends the program when `Heap` has no memory for a block of a pattern
/// that cannot fail, as a vector does.
fn no_heap<U: CodeUnit>(units: usize) -> ! {
    let layout = std::alloc::Layout::array::<U>(units);
    std::alloc::handle_alloc_error(layout.unwrap_or(std::alloc::Layout::new::<U>()))
}

impl<U: CodeUnit> Code<U> {
    /// `pcre2_code_copy_with_tables()`. A copy of the pattern with a copy of
    /// its character tables, which it has to itself. `clone()` is
    /// `pcre2_code_copy()`, which shares the tables.
    pub fn copy_with_tables(&self) -> Code<U> {
        self.try_copy_with_tables()
            .unwrap_or_else(|| no_heap::<U>(self.layout.code_end))
    }

    /// A compiled pattern made of its parts, also for the tests that run
    /// the code of the original. The lists of characters have their padding
    /// in front. The sizes and the magic number of the header are set here.
    #[doc(hidden)]
    pub fn from_parts(
        mut header: Header,
        tables: Tables,
        name_table: &[U],
        char_lists: &[U],
        code: &[U],
    ) -> Self {
        let unit = unit_bytes::<U>();
        let names_end = REAL_CODE_SIZE / unit + name_table.len();
        let code_start = names_end + char_lists.len();
        let layout = Layout {
            names_end,
            code_start,
            code_end: code_start + code.len(),
        };
        header.magic_number = MAGIC_NUMBER;
        header.code_start = (code_start * unit) as u64;
        header.blocksize = (layout.code_end * unit) as u64;
        let Some(mut block) = Heap.block::<U>(layout.code_end * unit) else {
            no_heap::<U>(layout.code_end)
        };
        let parts = name_table.iter().chain(char_lists).chain(code);
        let places = block.extend(layout.code_end).iter_mut();
        for (place, part) in places.skip(REAL_CODE_SIZE / unit).zip(parts) {
            *place = *part;
        }
        Code {
            header,
            tables: PatternTables::Given(tables),
            block,
            memory: Heap,
            layout,
            native: OnceLock::new(),
            hot: OnceLock::new(),
            plan: OnceLock::new(),
        }
    }
}

impl<U: CodeUnit> Clone for Code<U> {
    /// `pcre2_code_copy()`.
    fn clone(&self) -> Self {
        self.copy()
            .unwrap_or_else(|| no_heap::<U>(self.layout.code_end))
    }
}

impl<U: CodeUnit, M: Memory> std::fmt::Debug for Code<U, M> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.real_code().fmt(f)
    }
}

/// The size of `pcre2_real_code`, the header of a compiled pattern in the
/// 64-bit build of the original.
pub(crate) const REAL_CODE_SIZE: usize = 152;

/// The value of the bytes of padding in a compiled pattern, which the
/// original sets so that serialized patterns have no undefined bytes.
pub(crate) const PADDING_BYTES: u32 = 0xcdcd_cdcd;

/// The offset in `pcre2_real_code` of its first field after the pointers,
/// which are the memory functions, the tables and the JIT code.
pub(crate) const HEADER_OFFSET: usize = 40;

/// The fields of `pcre2_real_code` after its pointers, with the layout of
/// the 64-bit build of the original, where they are the bytes from 40 to
/// 152 of the block of a compiled pattern. The alignment keeps the size on
/// a machine that aligns 64-bit numbers to four bytes.
#[doc(hidden)]
#[repr(C, align(8))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Header {
    /// The code units below 256 that can start a match.
    pub start_bitmap: [u8; 32],
    /// The size of the block of the original in bytes, with the whole of
    /// `pcre2_real_code`, the table of names, the lists of characters and
    /// the code.
    pub blocksize: u64,
    /// The offset of the code in that block, in bytes.
    pub code_start: u64,
    pub magic_number: u32,
    /// The options of the caller.
    pub compile_options: u32,
    /// The options with the ones that the pattern sets.
    pub overall_options: u32,
    pub extra_options: u32,
    pub flags: u32,
    pub limit_heap: u32,
    pub limit_match: u32,
    pub limit_depth: u32,
    pub first_codeunit: u32,
    pub last_codeunit: u32,
    pub bsr_convention: u16,
    pub newline_convention: u16,
    /// The length of the longest lookbehind, in characters.
    pub max_lookbehind: u16,
    /// The least length of a match, in characters.
    pub minlength: u16,
    /// The highest number of a capture group.
    pub top_bracket: u16,
    /// The highest number of a group that a back reference refers to.
    pub top_backref: u16,
    pub name_entry_size: u16,
    pub name_count: u16,
    pub optimization_flags: u32,
}

// The layout of `pcre2_real_code` in pcre2_intmodedep.h.
const _: () = {
    use std::mem::{offset_of, size_of};
    assert!(size_of::<Header>() == REAL_CODE_SIZE - HEADER_OFFSET);
    assert!(offset_of!(Header, start_bitmap) == 40 - HEADER_OFFSET);
    assert!(offset_of!(Header, blocksize) == 72 - HEADER_OFFSET);
    assert!(offset_of!(Header, code_start) == 80 - HEADER_OFFSET);
    assert!(offset_of!(Header, magic_number) == 88 - HEADER_OFFSET);
    assert!(offset_of!(Header, compile_options) == 92 - HEADER_OFFSET);
    assert!(offset_of!(Header, overall_options) == 96 - HEADER_OFFSET);
    assert!(offset_of!(Header, extra_options) == 100 - HEADER_OFFSET);
    assert!(offset_of!(Header, flags) == 104 - HEADER_OFFSET);
    assert!(offset_of!(Header, limit_heap) == 108 - HEADER_OFFSET);
    assert!(offset_of!(Header, limit_match) == 112 - HEADER_OFFSET);
    assert!(offset_of!(Header, limit_depth) == 116 - HEADER_OFFSET);
    assert!(offset_of!(Header, first_codeunit) == 120 - HEADER_OFFSET);
    assert!(offset_of!(Header, last_codeunit) == 124 - HEADER_OFFSET);
    assert!(offset_of!(Header, bsr_convention) == 128 - HEADER_OFFSET);
    assert!(offset_of!(Header, newline_convention) == 130 - HEADER_OFFSET);
    assert!(offset_of!(Header, max_lookbehind) == 132 - HEADER_OFFSET);
    assert!(offset_of!(Header, minlength) == 134 - HEADER_OFFSET);
    assert!(offset_of!(Header, top_bracket) == 136 - HEADER_OFFSET);
    assert!(offset_of!(Header, top_backref) == 138 - HEADER_OFFSET);
    assert!(offset_of!(Header, name_entry_size) == 140 - HEADER_OFFSET);
    assert!(offset_of!(Header, name_count) == 142 - HEADER_OFFSET);
    assert!(offset_of!(Header, optimization_flags) == 144 - HEADER_OFFSET);
};

/// The contents of a compiled pattern as the code that reads it sees them.
/// `pcre2_real_code` of the original, with the table of names, the lists of
/// characters and the code that follow it there. The fields of the header
/// are read through the view, as in `re.flags`.
#[doc(hidden)]
#[derive(Debug)]
pub struct RealCode<'a, U: CodeUnit = u8> {
    pub header: &'a Header,
    /// The character tables.
    pub tables: &'a [u8; TABLES_LENGTH],
    /// The table of names, in which an entry has the number of a group and
    /// its name. The original keeps it between the header and the code.
    pub name_table: &'a [U],
    /// The lists of characters of the extended classes, which follow the
    /// table of names in the original. They start at a multiple of four
    /// bytes after padding and end where the code starts. The code refers
    /// to them by their distance from that end. The lists are code units
    /// of the block and have values of 16 and of 32 bits in the byte order
    /// of the machine, which `xclass::item` reads.
    pub char_lists: &'a [U],
    pub code: &'a [U],
}

impl<U: CodeUnit> Clone for RealCode<'_, U> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<U: CodeUnit> RealCode<'_, U> {
    /// The address of the code, which tells a compiled pattern from every
    /// other one, also from a copy of it. The original compares the
    /// pointers to two patterns.
    #[inline]
    pub fn id(&self) -> usize {
        self.code.as_ptr().addr()
    }
}

/// A compiled pattern that the functions of the library read. `Code` is
/// one, and so is the view of a pattern that lies somewhere else, such as
/// in a block of the C interface.
pub trait Compiled<U: CodeUnit> {
    /// The contents of the compiled pattern.
    #[doc(hidden)]
    fn real_code(&self) -> RealCode<'_, U>;

    /// php-pcre: the header and the tables of the pattern, without the parts
    /// of its block that `real_code()` cuts out.
    #[doc(hidden)]
    #[inline]
    fn parts(&self) -> (&Header, &[u8; TABLES_LENGTH]) {
        let re = self.real_code();
        (re.header, re.tables)
    }

    /// The native code of the pattern.
    #[doc(hidden)]
    #[inline]
    fn native(&self) -> Option<&NativeCode> {
        None
    }

    /// What a match works out from the pattern alone. php-pcre: a compiled
    /// pattern keeps it.
    #[doc(hidden)]
    #[inline]
    fn plan(&self) -> Plan {
        Plan::of(self.real_code())
    }

    /// Counts a search that looked at `len` code units, and gives the
    /// pattern the native code that it was promised once it is hot.
    #[doc(hidden)]
    #[inline]
    fn warm(&self, _len: usize) {}

    /// Whether the searches of the pattern count for native code that it
    /// was promised and does not have yet.
    #[doc(hidden)]
    #[inline]
    fn warming(&self) -> bool {
        false
    }
}

impl<U: CodeUnit, M: Memory> Compiled<U> for Code<U, M> {
    #[inline]
    fn real_code(&self) -> RealCode<'_, U> {
        Code::real_code(self)
    }

    #[inline]
    fn parts(&self) -> (&Header, &[u8; TABLES_LENGTH]) {
        (&self.header, &self.tables)
    }

    #[inline]
    fn native(&self) -> Option<&NativeCode> {
        self.native.get()
    }

    #[inline]
    fn plan(&self) -> Plan {
        *self.plan.get_or_init(|| Plan::of(self.real_code()))
    }

    #[inline]
    fn warm(&self, len: usize) {
        Code::warm(self, len)
    }

    #[inline]
    fn warming(&self) -> bool {
        self.native.get().is_none() && self.hot.get().is_some()
    }
}

impl<U: CodeUnit> Compiled<U> for RealCode<'_, U> {
    #[inline]
    fn real_code(&self) -> RealCode<'_, U> {
        *self
    }
}

/// A pointer to a compiled pattern stands for the pattern.
macro_rules! compiled_through {
    ($($pointer:ty),*) => {$(
        impl<U: CodeUnit, P: Compiled<U> + ?Sized> Compiled<U> for $pointer {
            #[inline]
            fn real_code(&self) -> RealCode<'_, U> {
                (**self).real_code()
            }

            #[inline]
            fn parts(&self) -> (&Header, &[u8; TABLES_LENGTH]) {
                (**self).parts()
            }

            #[inline]
            fn native(&self) -> Option<&NativeCode> {
                (**self).native()
            }

            #[inline]
            fn plan(&self) -> Plan {
                (**self).plan()
            }

            #[inline]
            fn warm(&self, len: usize) {
                (**self).warm(len)
            }

            #[inline]
            fn warming(&self) -> bool {
                (**self).warming()
            }
        }
    )*};
}

compiled_through!(&P, Box<P>, std::rc::Rc<P>, std::sync::Arc<P>);

impl<U: CodeUnit> Copy for RealCode<'_, U> {}

impl<U: CodeUnit> std::ops::Deref for RealCode<'_, U> {
    type Target = Header;

    #[inline]
    fn deref(&self) -> &Header {
        self.header
    }
}

/// The data that the passes over a pattern share, `compile_block` of the
/// original.
pub(crate) struct CompileBlock<'a, U: CodeUnit = u8> {
    /// The pattern as the parser compares it with ASCII characters,
    /// where a code unit above 255 stands as 0x80.
    pub pattern: ByteView<'a, U>,
    /// The pattern itself, from which the characters are read.
    pub upattern: &'a [U],
    /// The character tables.
    pub tables: &'a [u8; TABLES_LENGTH],
    /// The table of character types.
    pub ctypes: &'a [u8],
    /// The table that flips the case of a character.
    pub fcc: &'a [u8],
    /// The maps of the characters of each type.
    pub cbits: &'a [u8],
    pub newline: Newline,
    /// The count of capture groups so far.
    pub bracount: u32,
    /// The flags that go into the compiled pattern.
    pub external_flags: u32,
    /// The offset in the pattern of an error.
    pub erroroffset: usize,
    /// The offsets of the first back references to the groups 1 to 9, which
    /// have no room for them in the parsed pattern.
    pub small_ref_offset: [usize; 10],
    /// The limit on the nesting of parentheses.
    pub parens_nest_limit: u32,
    /// The options of the caller with the ones that the items at the start
    /// of the pattern add.
    pub external_options: u32,
    /// The pattern has a lookbehind assertion.
    pub has_lookbehind: bool,
    /// The length of the longest lookbehind, in characters.
    pub max_lookbehind: i32,
    /// The limit on the length of a lookbehind whose branches vary in
    /// length.
    pub max_varlookbehind: u32,
    /// The highest number of a group that a back reference refers to.
    pub top_backref: u32,
    /// A bit for each group below 32 that a back reference refers to. The
    /// lowest bit stands for the higher groups as well.
    pub backref_map: u32,
    /// `REQ_VARY` after an item of variable length, for the flags of a
    /// required code unit.
    pub req_varyopt: u32,
    /// The count of open assertions.
    pub assert_depth: u16,
    /// The count of groups that the code generator is inside.
    pub parens_depth: u16,
    /// The greatest count of groups that the parser was inside at once,
    /// which tells the passes after it how deep the pattern nests.
    pub nest_max: u16,
    /// The guard of the caller, which can stop the compilation of a deeply
    /// nested pattern.
    pub stack_guard: Option<&'a GuardFn>,
    /// The pattern has (*ACCEPT).
    pub had_accept: bool,
    /// The pattern has (*PRUNE) or (*SKIP).
    pub had_pruneorskip: bool,
    /// The pattern has a call of a group or of the whole pattern.
    pub had_recurse: bool,
    /// The pattern has a call of the whole pattern.
    pub had_whole_pattern_recurse: bool,
    /// The groups with names, in the order of the pattern. The first pass
    /// leaves them here, in the memory of `pcre2_compile()` for them.
    pub named_groups: &'a [cgroup::NamedGroup],
    /// The size of an entry of the name table.
    pub name_entry_size: u16,
    /// A name stands for more than one group. The original sets this and
    /// reads the mark in the entries of the list instead.
    pub dupnames: bool,
    /// The parsed pattern, which the first pass leaves here. It stands in
    /// the memory of `pcre2_compile()` for it.
    pub parsed_pattern: &'a mut [u32],
    /// The size in bytes of the lists of characters of the classes so
    /// far, a multiple of four.
    pub char_lists_size: usize,
}

/// What the start of `pcre2_compile()` finds out before the pattern itself
/// is parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Start {
    /// The options of the caller, with PCRE2_UTF when it is implied.
    options: u32,
    /// The options with the ones that pattern-start items add.
    external_options: u32,
    /// The extra options with the ones that pattern-start items add.
    xoptions: u32,
    /// The flags for limits and conventions that the pattern sets.
    setflags: u32,
    /// The limits set by the pattern, or `u32::MAX`.
    limit_heap: u32,
    limit_match: u32,
    limit_depth: u32,
    /// The `\R` convention of the pattern or of the context.
    bsr: u32,
    /// The newline convention of the pattern or of the context.
    newline: u32,
    /// The enabled optimizations.
    optim_flags: u32,
    /// The offset of the real pattern after the pattern-start items.
    skipatstart: usize,
    utf: bool,
}

/// The pattern-start item for UTF that names the width of the library,
/// `STRING_UTFn_RIGHTPAR` of the original.
fn utf_item<U: CodeUnit>() -> &'static [u8] {
    match U::WIDTH {
        8 => b"UTF8)",
        16 => b"UTF16)",
        _ => b"UTF32)",
    }
}

#[cfg(test)]
fn pattern_start<U: CodeUnit>(
    upattern: &[U],
    options: u32,
    ccontext: &CompileContext,
) -> Result<Start, CompileError> {
    start_of(upattern, options, ccontext)
}

/// The first part of `pcre2_compile()`. Checks the options and reads the
/// items at the start of the pattern.
fn start_of<U: CodeUnit>(
    upattern: &[U],
    mut options: u32,
    ccontext: &CompileContext,
) -> Result<Start, CompileError> {
    let pattern = ByteView::new(upattern);
    // PCRE2_MATCH_INVALID_UTF implies UTF.
    if options & PCRE2_MATCH_INVALID_UTF != 0 {
        options |= PCRE2_UTF;
    }

    // All undefined public option bits must be zero.
    if options & !PUBLIC_COMPILE_OPTIONS != 0
        || ccontext.compile_extra_options() & !PUBLIC_COMPILE_EXTRA_OPTIONS != 0
    {
        return Err(CompileError::new(ERR17, 0));
    }

    if options & PCRE2_LITERAL != 0
        && (options & !PUBLIC_LITERAL_COMPILE_OPTIONS != 0
            || ccontext.compile_extra_options() & !PUBLIC_LITERAL_COMPILE_EXTRA_OPTIONS != 0)
    {
        return Err(CompileError::new(ERR92, 0));
    }

    let patlen = pattern.len();
    if patlen > ccontext.max_pattern_length() {
        return Err(CompileError::new(ERR88, 0));
    }

    // Optimization options can override the flags of the compile context.
    // Some options that disable optimizations are older than the flags.
    let mut optim_flags = ccontext.optimization_flags();
    if options & PCRE2_NO_AUTO_POSSESS != 0 {
        optim_flags &= !PCRE2_OPTIM_AUTO_POSSESS;
    }
    if options & PCRE2_NO_DOTSTAR_ANCHOR != 0 {
        optim_flags &= !PCRE2_OPTIM_DOTSTAR_ANCHOR;
    }
    if options & PCRE2_NO_START_OPTIMIZE != 0 {
        optim_flags &= !PCRE2_OPTIM_START_OPTIMIZE;
    }

    let mut external_options = options;
    let mut xoptions = ccontext.compile_extra_options();
    let mut setflags = 0;
    let mut limit_heap = u32::MAX;
    let mut limit_match = u32::MAX;
    let mut limit_depth = u32::MAX;
    let mut newline = 0;
    let mut bsr = 0;
    let mut skipatstart = 0;

    // Unless PCRE2_LITERAL is set, check for global one-time option settings
    // at the start of the pattern.
    if options & PCRE2_LITERAL == 0 {
        while patlen - skipatstart >= 2 && pattern.has_at(skipatstart, b"(*") {
            let utf_item = (utf_item::<U>(), Pso::Opt(PCRE2_UTF));
            let Some(&(name, pso)) = std::iter::once(&utf_item)
                .chain(PSO_LIST)
                .find(|(name, _)| pattern.has_at(skipatstart + 2, name))
            else {
                break;
            };
            skipatstart += name.len() + 2;

            match pso {
                Pso::Opt(bit) => external_options |= bit,
                Pso::Xopt(bit) => xoptions |= bit,
                Pso::Flg(bit) => setflags |= bit,
                Pso::Nl(convention) => {
                    newline = convention;
                    setflags |= PCRE2_NL_SET;
                }
                Pso::Bsr(convention) => {
                    bsr = convention;
                    setflags |= PCRE2_BSR_SET;
                }
                Pso::LimitHeap | Pso::LimitMatch | Pso::LimitDepth => {
                    let mut c: u32 = 0;
                    let mut pp = skipatstart;
                    while pp < patlen && pattern[pp].is_ascii_digit() {
                        // Stop before the number can overflow.
                        if c > u32::MAX / 10 - 1 {
                            break;
                        }
                        c = c * 10 + u32::from(pattern[pp] - b'0');
                        pp += 1;
                    }
                    if pp >= patlen || pp == skipatstart || pattern[pp] != b')' {
                        return Err(CompileError::new(ERR60, pp));
                    }
                    match pso {
                        Pso::LimitHeap => limit_heap = c,
                        Pso::LimitMatch => limit_match = c,
                        _ => limit_depth = c,
                    }
                    skipatstart = pp + 1;
                }
                Pso::Optmz(bit) => {
                    optim_flags &= !bit;
                    // The three original items that disable optimizations
                    // also set the corresponding option, for backward
                    // compatibility.
                    external_options |= match bit {
                        PCRE2_OPTIM_AUTO_POSSESS => PCRE2_NO_AUTO_POSSESS,
                        PCRE2_OPTIM_DOTSTAR_ANCHOR => PCRE2_NO_DOTSTAR_ANCHOR,
                        PCRE2_OPTIM_START_OPTIMIZE => PCRE2_NO_START_OPTIMIZE,
                        _ => 0,
                    };
                }
            }
        }
    }

    // Check UTF. The option given by the caller locks it out, the one that
    // the pattern may have added does not.
    let utf = external_options & PCRE2_UTF != 0;
    if utf && options & PCRE2_NEVER_UTF != 0 {
        return Err(CompileError::new(ERR74, skipatstart));
    }

    // A UTF pattern must be a valid UTF string. The error has the offset
    // of the bad character.
    if utf && options & PCRE2_NO_UTF_CHECK == 0 {
        if let Err(error) = U::valid_utf(upattern) {
            return Err(CompileError::new(error.code, error.offset));
        }
    }

    // UTF-16 has no form for a surrogate, so an escape cannot give one.
    if utf
        && U::WIDTH == 16
        && ccontext.compile_extra_options() & PCRE2_EXTRA_ALLOW_SURROGATE_ESCAPES != 0
    {
        return Err(CompileError::new(ERR91, skipatstart));
    }

    // Check the UCP lockout.
    let ucp = external_options & PCRE2_UCP != 0;
    if ucp && external_options & PCRE2_NEVER_UCP != 0 {
        return Err(CompileError::new(ERR75, skipatstart));
    }

    if xoptions & PCRE2_EXTRA_TURKISH_CASING != 0 {
        if !utf && !ucp {
            return Err(CompileError::new(ERR104, skipatstart));
        }
        // In the 8-bit library the Turkish letters need UTF.
        if U::WIDTH == 8 && !utf {
            return Err(CompileError::new(ERR105, skipatstart));
        }
        if xoptions & PCRE2_EXTRA_CASELESS_RESTRICT != 0 {
            return Err(CompileError::new(ERR106, skipatstart));
        }
    }

    // A convention that the pattern does not set comes from the context.
    if bsr == 0 {
        bsr = ccontext.bsr();
    }
    if newline == 0 {
        newline = ccontext.newline();
    }

    Ok(Start {
        options,
        external_options,
        xoptions,
        setflags,
        limit_heap,
        limit_match,
        limit_depth,
        bsr,
        newline,
        optim_flags,
        skipatstart,
        utf,
    })
}

/// Replaces the number of the group in every call by the offset of the
/// group in the code. A call of the whole pattern has the offset zero.
///
/// The last groups that were found are kept, like in the original, so that
/// a group with many calls is found once. The search for a group starts at
/// a kept group with a lower number, because a group with a higher number
/// starts to the right of it.
fn set_recursion_offsets<U: CodeUnit>(code: &mut [U], utf: bool) -> Result<(), i32> {
    const RSCAN_CACHE_SIZE: usize = 8;
    let mut cache = [(0u32, 0usize); RSCAN_CACHE_SIZE];
    let mut ccount = 0;
    let mut start = RSCAN_CACHE_SIZE;

    let mut next = find_recurse(code, 0, utf);
    while let Some(rcode) = next {
        let groupnumber = reader::link(code, rcode + 1) as u32;
        let mut rgroup = 0;
        if groupnumber != 0 {
            let mut search_from = 0;
            let mut found = None;
            let mut p = start;
            for _ in 0..ccount {
                let (number, group) = cache[p];
                if groupnumber == number {
                    found = Some(group);
                    break;
                }
                if groupnumber > number {
                    search_from = group;
                }
                p = (p + 1) % RSCAN_CACHE_SIZE;
            }
            rgroup = match found {
                Some(group) => group,
                None => {
                    let group =
                        find_bracket(code, search_from, utf, groupnumber as i32).ok_or(ERR53)?;
                    start = start.checked_sub(1).unwrap_or(RSCAN_CACHE_SIZE - 1);
                    cache[start] = (groupnumber, group);
                    ccount = (ccount + 1).min(RSCAN_CACHE_SIZE);
                    group
                }
            };
        }
        if U::LINK_SIZE == 2 {
            code[rcode + 1] = U::from_u32((rgroup >> 8) as u32);
            code[rcode + 2] = U::from_u32((rgroup & 0xff) as u32);
        } else {
            code[rcode + 1] = U::from_u32(rgroup as u32);
        }
        next = find_recurse(code, rcode + 1 + U::LINK_SIZE, utf);
    }
    Ok(())
}

/// The blocks that `pcre2_compile()` asks the caller for after the first
/// pass has begun, when its arrays on the stack are too small. The call
/// gives them back when it ends, in the order of the original,
/// pcre2_compile.c, EXIT.
struct Scratch<'m, M: Memory> {
    /// The groups with names, for more than `NAMED_GROUP_LIST_SIZE`.
    names: Option<M::Block<cgroup::NamedGroup>>,
    groupinfo: Groupinfo<M>,
    memory: &'m M,
}

/// Where the lengths of the groups are, which the check of the lookbehinds
/// keeps. `cb.groupinfo` of the original.
enum Groupinfo<M: Memory> {
    /// In the array on the stack.
    Stack,
    Block(M::Block<u32>),
    /// The request for a block failed. The original then has a null
    /// pointer here, which it passes to the free function of the caller.
    Refused,
}

impl<M: Memory> Drop for Scratch<'_, M> {
    fn drop(&mut self) {
        self.names = None;
        match std::mem::replace(&mut self.groupinfo, Groupinfo::Stack) {
            Groupinfo::Refused => self.memory.free_null(),
            // A block goes back here.
            Groupinfo::Stack | Groupinfo::Block(_) => {}
        }
    }
}

/// Runs a part of a compilation with an array of zeros on the stack. The
/// array is in a call of its own, so the stack has no array but the one
/// that the pattern needs.
#[inline(never)]
fn with_array<R, const N: usize>(run: impl FnOnce(&mut [u32]) -> R) -> R {
    let mut array = [0u32; N];
    run(&mut array)
}

/// `pcre2_compile()`. Compiles a pattern with the given `PCRE2_` options.
/// Without a context the default settings apply.
pub fn compile<U: CodeUnit>(
    upattern: &[U],
    options: u32,
    ccontext: Option<&CompileContext>,
) -> Result<Code<U>, CompileError> {
    compile_in(upattern, options, ccontext, &Heap)
}

/// `pcre2_compile()` with the memory functions of a caller. The compiled
/// pattern is one block of them with the size that the original asks for,
/// which is requested when the first run of the code generator has found
/// the length of the code. The passes before it have the arrays of the
/// original on the stack and ask for the blocks of the original when a
/// pattern needs more, which go back when the call ends. A failed request
/// gives the error of the original for no memory.
pub fn compile_in<U: CodeUnit, M: Memory>(
    upattern: &[U],
    options: u32,
    ccontext: Option<&CompileContext>,
    memory: &M,
) -> Result<Code<U, M>, CompileError> {
    let default_context = CompileContext::new();
    let ccontext = ccontext.unwrap_or(&default_context);
    let (header, block) = compile_parts(upattern, options, ccontext, ccontext.parts(), memory)?;
    let tables = PatternTables::Given(ccontext.character_tables());
    Code::in_block(header, tables, block, memory).ok_or(CompileError::new(ERR23, 0))
}

/// `compile_in()` with the character tables and the stack guard apart from
/// the numbers of the context. Gives the header and the block of the
/// pattern, which the C interface makes its pattern of. The tables are
/// not copied.
pub fn compile_parts<U: CodeUnit, M: Memory>(
    upattern: &[U],
    options: u32,
    ccontext: &CompileContext,
    parts: CompileParts<'_>,
    memory: &M,
) -> Result<(Header, M::Block<U>), CompileError> {
    let start = start_of(upattern, options, ccontext)?;

    // Put the newline convention into the form that the code tests. A
    // context accepts no other convention.
    let newline = Newline::from_convention(start.newline)
        .ok_or(CompileError::new(ERR56, start.skipatstart))?;

    // The blocks of the passes go back in the order of the original when
    // the call ends. That is the parsed pattern, which is declared last
    // here, the groups with names and the lengths of the groups.
    let mut scratch = Scratch {
        names: None,
        groupinfo: Groupinfo::Stack,
        memory,
    };
    let mut parsed_block = None;

    // The parsed pattern needs no more elements than this. The original
    // has an array on its stack for them, and a pattern that needs more
    // gets a block. Without memory for it the original gives this error.
    let no_memory = CompileError::new(ERR21, 0);
    let real_pattern = upattern.get(start.skipatstart..).unwrap_or(&[]);
    let extra_options = ccontext.compile_extra_options();
    // A count that overflows makes a pattern that is too large.
    let too_large = CompileError::new(ERR20, 0);
    let parsed_size = parsed_size_needed(real_pattern, start.utf, start.options, extra_options)
        .ok_or(too_large)?;
    let mut rest = |room: &mut [u32]| {
        let parsed = Parsed::new(room, parsed_size);
        compile_parsed(
            upattern,
            &start,
            newline,
            ccontext,
            parts,
            parsed,
            &mut scratch,
        )
    };
    if parsed_size > PARSED_PATTERN_DEFAULT_SIZE {
        let bytes = parsed_size.checked_mul(size_of::<u32>()).ok_or(too_large)?;
        let block = memory.block::<u32>(bytes).ok_or(no_memory)?;
        rest(parsed_block.insert(block).extend(parsed_size))
    } else if parsed_size > SHORT_PARSED_PATTERN_SIZE {
        with_array::<_, PARSED_PATTERN_DEFAULT_SIZE>(rest)
    } else {
        // An array is set to zeros before its use, which the original does
        // without. So a short pattern, as most are, has a short array.
        with_array::<_, SHORT_PARSED_PATTERN_SIZE>(rest)
    }
}

/// `pcre2_compile()` from its first pass on, which writes the parsed
/// pattern to the room that it is given.
fn compile_parsed<U: CodeUnit, M: Memory>(
    upattern: &[U],
    start: &Start,
    newline: Newline,
    ccontext: &CompileContext,
    parts: CompileParts<'_>,
    parsed: Parsed,
    scratch: &mut Scratch<M>,
) -> Result<(Header, M::Block<U>), CompileError> {
    let memory = scratch.memory;
    let mut named_groups = [cgroup::NamedGroup::default(); NAMED_GROUP_LIST_SIZE];
    let parse_memory = ParseMemory {
        parsed,
        names: NameList::new(&mut named_groups, &mut scratch.names, memory),
    };

    let tables = parts.tables;
    let mut cb = CompileBlock {
        pattern: ByteView::new(upattern),
        upattern,
        tables,
        ctypes: &tables[CTYPES_OFFSET..],
        fcc: &tables[FCC_OFFSET..],
        cbits: &tables[CBITS_OFFSET..],
        newline,
        bracount: 0,
        external_flags: 0,
        erroroffset: 0,
        small_ref_offset: [PCRE2_UNSET; 10],
        parens_nest_limit: ccontext.parens_nest_limit(),
        external_options: start.external_options,
        has_lookbehind: false,
        max_lookbehind: 0,
        max_varlookbehind: ccontext.max_varlookbehind(),
        top_backref: 0,
        backref_map: 0,
        req_varyopt: 0,
        assert_depth: 0,
        parens_depth: 0,
        nest_max: 0,
        stack_guard: parts.stack_guard,
        had_accept: false,
        had_pruneorskip: false,
        had_recurse: false,
        had_whole_pattern_recurse: false,
        named_groups: &[],
        name_entry_size: 0,
        dupnames: false,
        parsed_pattern: &mut [],
        char_lists_size: 0,
    };

    // The first pass turns the pattern into its parsed form, with escapes
    // interpreted and comments removed.
    if let Err(code) = parse::parse_regex(
        start.skipatstart,
        start.external_options,
        start.xoptions,
        &mut cb,
        parse_memory,
    ) {
        return Err(CompileError::new(code, cb.erroroffset));
    }

    // The check of the lookbehinds and the code generator take no stack
    // for the depth of the pattern. They run on the stack of the caller,
    // and so does the stack guard of the caller.
    if cb.has_lookbehind {
        measure_lookbehinds(&mut cb, &mut scratch.groupinfo, memory)?;
    }
    // The blocks of the classes and of the lists of groups after calls,
    // which the first run of the code generator asks for and the second run
    // gives back one by one. After an error the ones that are left go back
    // in their order, after the block of the pattern and before the blocks
    // of the passes above. pcre2_compile.c, HAD_ERROR.
    let mut data = memory.chain::<u32>();
    let sizes = measure_code(&mut cb, start, ccontext, &mut data, memory)?;

    // The block of the pattern, the one request that stays after the call.
    // An error from here on gives it back before the blocks of the passes.
    let units = sizes.blocksize::<U>() / unit_bytes::<U>();
    let no_memory = CompileError::new(ERR21, 0);
    let mut block = memory.block::<U>(sizes.blocksize::<U>()).ok_or(no_memory)?;
    let room = block.extend(units).get_mut(..units).ok_or(no_memory)?;

    // The second run of the code generator writes the code into the block.
    // The scans of the code after it for the anchoring, the first code
    // unit and the study work in the block and take no stack for the depth
    // of the pattern either.
    let header = write_code(&mut cb, start, &sizes, room, &mut data, memory)?;
    Layout::of::<U>(&header, block.ready().len()).ok_or(CompileError::new(ERR23, 0))?;
    Ok((header, block))
}

/// The sizes of the parts of the block of a pattern, which the first run
/// of the code generator finds.
struct Sizes {
    /// The length of the code in code units, with the opcode that ends it.
    length: usize,
    /// The size of the table of names in code units.
    names: usize,
    /// The size in bytes of what stands between `pcre2_real_code` and the
    /// code. That is the table of names and, when there are lists of
    /// characters, the padding to a multiple of four bytes and the lists.
    before_code: usize,
}

impl Sizes {
    /// The size in bytes of the block, `re_blocksize` of the original.
    fn blocksize<U: CodeUnit>(&self) -> usize {
        REAL_CODE_SIZE + self.before_code + self.length * unit_bytes::<U>()
    }
}

/// The part of `pcre2_compile()` that sets the lengths of the branches of
/// the lookbehinds. A reference or a call inside one is measured by the
/// group it refers to, and the check keeps the lengths of the groups that
/// it has measured, two values for each group. They are in an array on the
/// stack, as in the original, or in a block of the caller for a pattern
/// with more groups than the array has room for.
fn measure_lookbehinds<U: CodeUnit, M: Memory>(
    cb: &mut CompileBlock<U>,
    block: &mut Groupinfo<M>,
    memory: &M,
) -> Result<(), CompileError> {
    let mut stack_groupinfo = [0u32; GROUPINFO_DEFAULT_SIZE];
    let groups = cb.bracount as usize;
    let groupinfo = if groups >= GROUPINFO_DEFAULT_SIZE / 2 {
        let count = 2 * (groups + 1);
        let got = memory.block::<u32>(count * size_of::<u32>());
        *block = got.map_or(Groupinfo::Refused, Groupinfo::Block);
        match block {
            Groupinfo::Block(block) if block.capacity() >= count => block.extend(count),
            _ => return Err(CompileError::new(ERR21, 0)),
        }
    } else {
        &mut stack_groupinfo[..]
    };
    lookbehind::check_lookbehinds(cb, groupinfo, memory)
        .map_err(|code| CompileError::new(code, cb.erroroffset))
}

/// Runs the first run of the code generator with its workspace, an array
/// of `N` code units on the stack, `cworkspace` of the original. The array
/// is in a call of its own, so the passes after the run have the stack
/// without it.
#[inline(never)]
fn with_workspace<U: CodeUnit, R, const N: usize>(run: impl FnOnce(&mut [U]) -> R) -> R {
    let mut workspace = [U::default(); N];
    run(&mut workspace)
}

/// The part of `pcre2_compile()` after the first pass that finds the size
/// of the compiled pattern. It runs the code generator for the first time,
/// in a workspace. The blocks that the run asks the caller for are left in
/// `data` for the second run.
fn measure_code<U: CodeUnit, M: Memory>(
    cb: &mut CompileBlock<U>,
    start: &Start,
    ccontext: &CompileContext,
    data: &mut M::Chain<u32>,
    memory: &M,
) -> Result<Sizes, CompileError> {
    // The first run of the code generator finds the length of the code.
    // An error that sets no offset of its own is at the end of the pattern.
    cb.erroroffset = cb.upattern.len();
    let first_run = |workspace: &mut [U]| {
        let mut generator = Generator::new(&mut *cb, workspace, true, data, memory);
        generator.put(0, OP_BRA);
        // The length starts with the opcode that ends the code.
        let length = match generator.compile_regex(start.external_options, start.xoptions, 1) {
            Ok(compiled) => compiled.length,
            Err(code) => return Err(CompileError::new(code, generator.cb.erroroffset)),
        };
        // An item that the checks between the items let write past the
        // workspace was not counted right.
        if generator.overflow {
            return Err(CompileError::new(ERR52, 0));
        }
        Ok(length)
    };
    // The size of the workspace goes by the size of a link, which the
    // width of the code units gives. pcre2_compile.c, COMPILE_WORK_SIZE.
    const LONG: usize = compile_work_size(2);
    const SHORT: usize = compile_work_size(1);
    let length = if U::LINK_SIZE == 2 {
        with_workspace::<U, _, LONG>(first_run)?
    } else {
        with_workspace::<U, _, SHORT>(first_run)?
    };
    // The lists of characters are counted in bytes, the code in code units.
    let unit_bytes = unit_bytes::<U>();
    let lists_size = cb.char_lists_size;
    let lists_units = lists_size / unit_bytes;
    let most = max_pattern_size::<U>();
    if length > most || lists_units > most || most - length < lists_units {
        return Err(CompileError::new(ERR20, 0));
    }

    // The table of names stands before the code, and after the table the
    // lists of characters of the classes, which start at a multiple of
    // four bytes. All count in bytes for the limit on the size of a
    // compiled pattern.
    let names = cb.named_groups.len() * usize::from(cb.name_entry_size);
    let mut before_code = names * unit_bytes;
    if lists_size != 0 {
        before_code = before_code.next_multiple_of(4);
    }
    let sizes = blocksize(before_code, lists_size, length, unit_bytes);
    let (before_code, size, with_header) = sizes.ok_or(CompileError::new(ERR20, 0))?;
    if size > ccontext.max_pattern_compiled_length() {
        return Err(CompileError::new(ERR101, 0));
    }
    if with_header.is_none() {
        return Err(CompileError::new(ERR20, 0));
    }
    Ok(Sizes {
        length,
        names,
        before_code,
    })
}

/// The sizes in bytes of what stands before the code and of that with the
/// code, and the size with `pcre2_real_code` as well when it fits in a
/// `usize`. Nothing comes back when the others do not fit, which 32 bits
/// allow in the wider libraries.
fn blocksize(
    names: usize,
    lists: usize,
    length: usize,
    unit_bytes: usize,
) -> Option<(usize, usize, Option<usize>)> {
    let before_code = names.checked_add(lists)?;
    let size = before_code.checked_add(length.checked_mul(unit_bytes)?)?;
    Some((before_code, size, size.checked_add(REAL_CODE_SIZE)))
}

/// The part of `pcre2_compile()` that fills the block of the pattern. The
/// table of names and the lists of characters are written in their places
/// after the room for `pcre2_real_code`, and the second run of the code
/// generator writes the code after them. Gives the header of the pattern.
/// The run gives the blocks of the first run in `data` back to the caller.
fn write_code<U: CodeUnit, M: Memory>(
    cb: &mut CompileBlock<U>,
    start: &Start,
    sizes: &Sizes,
    block: &mut [U],
    data: &mut M::Chain<u32>,
    memory: &M,
) -> Result<Header, CompileError> {
    let unit_bytes = unit_bytes::<U>();
    let internal = CompileError::new(ERR23, 0);
    let code_start = REAL_CODE_SIZE + sizes.before_code;
    let (before, code) = block
        .split_at_mut_checked(code_start / unit_bytes)
        .ok_or(internal)?;
    let (name_table, char_lists) = before
        .get_mut(REAL_CODE_SIZE / unit_bytes..)
        .and_then(|before| before.split_at_mut_checked(sizes.names))
        .ok_or(internal)?;

    let entry_size = usize::from(cb.name_entry_size);
    let mut tablecount = 0;
    for index in 0..cb.named_groups.len() {
        // A later entry of a name was added with the first one.
        if cb.named_groups[index].length > 0 {
            tablecount = cgroup::add_name_to_table(
                cb.upattern,
                cb.named_groups,
                index,
                name_table,
                entry_size,
                tablecount,
            );
        }
    }
    let name_table = &*name_table;

    // The padding between the table of names and the lists of characters
    // gets the bytes of the original, pcre2_compile.c, `name_table_padding`.
    if !char_lists.is_empty() {
        let names_bytes = sizes.names * unit_bytes;
        let padding = (names_bytes.next_multiple_of(4) - names_bytes) / unit_bytes;
        for unit in char_lists.iter_mut().take(padding) {
            *unit = U::from_u32(PADDING_BYTES);
        }
    }

    // The second run writes the code.
    cb.assert_depth = 0;
    cb.req_varyopt = 0;
    cb.had_accept = false;
    cb.had_pruneorskip = false;
    cb.char_lists_size = 0;
    let mut generator = Generator::new(&mut *cb, &mut *code, false, data, memory);
    generator.name_table = name_table;
    generator.char_lists = &mut *char_lists;
    generator.put(0, OP_BRA);
    let (nonempty, units, end) =
        match generator.compile_regex(start.external_options, start.xoptions, 0) {
            Ok(compiled) => (compiled.nonempty, compiled.cu, compiled.code_end),
            Err(code) => return Err(CompileError::new(code, generator.cb.erroroffset)),
        };
    generator.put(end, OP_END);
    let usedlength = end + 1;
    if usedlength > sizes.length || generator.overflow {
        return Err(internal);
    }

    // The block ends with the code that was written, which can be shorter
    // than the first run counted.
    let generated = Generated {
        name_table,
        char_lists,
        code: code.get_mut(..usedlength).ok_or(internal)?,
        nonempty,
        units,
    };
    let mut header = finish_compile(cb, start, generated, memory)?;
    header.magic_number = MAGIC_NUMBER;
    header.code_start = code_start as u64;
    header.blocksize = (code_start + usedlength * unit_bytes) as u64;
    Ok(header)
}

/// What the two runs of the code generator leave in the block of a
/// pattern.
struct Generated<'a, U: CodeUnit> {
    name_table: &'a [U],
    /// The lists of characters of the classes, with their padding in
    /// front.
    char_lists: &'a [U],
    code: &'a mut [U],
    /// Every match has at least one character.
    nonempty: bool,
    /// The first and the required code unit.
    units: generate::CodeUnits,
}

/// The part of `pcre2_compile()` after the code generator. It finishes
/// the code, finds what the optimizations of a match need and makes the
/// header of the compiled pattern, which lacks its sizes.
fn finish_compile<U: CodeUnit, M: Memory>(
    cb: &CompileBlock<U>,
    start: &Start,
    generated: Generated<U>,
    memory: &M,
) -> Result<Header, CompileError> {
    let Generated {
        name_table,
        char_lists,
        code,
        nonempty,
        units,
    } = generated;
    let names = cb.named_groups.len();

    // The calls of groups have the numbers of their groups. Now that the
    // code is in place they get the offsets of the groups instead.
    if cb.had_recurse {
        if let Err(code) = set_recursion_offsets(code, start.utf) {
            return Err(CompileError::new(code, cb.erroroffset));
        }
    }

    let mut flags = (U::WIDTH / 8) | cb.external_flags | start.setflags;
    if !nonempty {
        flags |= PCRE2_MATCH_EMPTY;
    }
    if cb.had_accept {
        flags |= PCRE2_HASACCEPT;
    }

    // Repeats of single items become possessive where what follows cannot
    // match what they match.
    if start.optim_flags & PCRE2_OPTIM_AUTO_POSSESS != 0 {
        let possess = crate::auto_possess::AutoPossess {
            utf: start.external_options & PCRE2_UTF != 0,
            ucp: start.external_options & PCRE2_UCP != 0,
            had_recurse: cb.had_recurse,
            had_whole_pattern_recurse: cb.had_whole_pattern_recurse,
            fcc: cb.fcc,
            cbits: cb.cbits,
            ctypes: cb.ctypes,
            char_lists,
        };
        if crate::auto_possess::auto_possessify(code, &possess) != 0 {
            return Err(CompileError::new(ERR80, 0));
        }
    }

    let code = &*code;
    let info = anchor::AnchorInfo {
        code,
        backref_map: cb.backref_map,
        had_pruneorskip: cb.had_pruneorskip,
        dotstar_anchor: start.optim_flags & PCRE2_OPTIM_DOTSTAR_ANCHOR != 0,
        // The passes go into the groups at the starts of branches. Their
        // depth is the one of the parsed pattern, and a possessive repeat
        // of a group may put one more group around it.
        depth: 2 * usize::from(cb.nest_max),
    };
    let mut overall_options = start.external_options;
    if overall_options & PCRE2_ANCHORED == 0 && info.is_anchored(0, 0, 0, false, memory) {
        overall_options |= PCRE2_ANCHORED;
    }
    let mut first_codeunit = 0;
    let mut last_codeunit = 0;
    // The least length that the first and the required code unit imply.
    let mut minminlength = 0;
    if start.optim_flags & PCRE2_OPTIM_START_OPTIMIZE != 0 {
        let utf = overall_options & PCRE2_UTF != 0;
        let ucp = overall_options & PCRE2_UCP != 0;
        // A code unit has another case when the tables or Unicode give it
        // one. In 8-bit UTF mode a code unit above 127 is a part of a
        // character and has no case. In 16 and 32 bits it is a character.
        let caseless = |unit: u32| {
            if unit < 128 || (!utf && !ucp && unit < 255) {
                u32::from(cb.fcc[unit as usize]) != unit
            } else if U::WIDTH == 8 {
                ucp && !utf && ucd_othercase(unit) != unit
            } else {
                (utf || ucp) && unit <= MAX_UTF_CODE_POINT && ucd_othercase(unit) != unit
            }
        };
        let generate::CodeUnits {
            mut firstcu,
            mut firstcuflags,
            mut reqcu,
            mut reqcuflags,
        } = units;
        // (*ACCEPT) can end a match before the required code unit.
        if cb.had_accept {
            reqcu = 0;
            reqcuflags = generate::REQ_NONE;
        }

        // A first code unit that an assertion at the start requires is
        // used. php-pcre: also when it is the required one, as in 10.44,
        // where the two then count as two characters of the least length,
        // so that /(?=a)b?a/ does not match "a" (10.45 leaves it out).
        if firstcuflags >= generate::REQ_NONE {
            let (asserted, assertedflags) = info.find_firstassertedcu(0, 0, memory);
            if assertedflags < generate::REQ_NONE {
                (firstcu, firstcuflags) = (asserted, assertedflags);
            }
        }

        if firstcuflags < generate::REQ_NONE {
            first_codeunit = firstcu;
            flags |= PCRE2_FIRSTSET;
            minminlength += 1;
            if firstcuflags & generate::REQ_CASELESS != 0 && caseless(firstcu) {
                flags |= PCRE2_FIRSTCASELESS;
            }
        } else if overall_options & PCRE2_ANCHORED == 0 && info.is_startline(0, 0, 0, false, memory)
        {
            flags |= PCRE2_STARTLINE;
        }

        if reqcuflags < generate::REQ_NONE {
            // In UTF mode a required code unit that continues the first
            // character adds no character to the least length. In UTF-8
            // that can be any two units above 127, in UTF-16 the halves of
            // a surrogate pair.
            let one_character = match U::WIDTH {
                8 => firstcu & 0x80 != 0 && reqcu & 0x80 != 0,
                16 => firstcu & 0xf800 == 0xd800 && reqcu & 0xfc00 == 0xdc00,
                _ => false,
            };
            if !utf || firstcuflags >= generate::REQ_NONE || !one_character {
                minminlength += 1;
            }
            // An anchored pattern uses it only after an item of varying
            // length.
            if overall_options & PCRE2_ANCHORED == 0 || reqcuflags & generate::REQ_VARY != 0 {
                last_codeunit = reqcu;
                flags |= PCRE2_LASTSET;
                if reqcuflags & generate::REQ_CASELESS != 0 && caseless(reqcu) {
                    flags |= PCRE2_LASTCASELESS;
                }
            }
        }
    }

    let mut header = Header {
        start_bitmap: [0; 32],
        compile_options: start.options,
        overall_options,
        extra_options: start.xoptions,
        flags,
        limit_heap: start.limit_heap,
        limit_match: start.limit_match,
        limit_depth: start.limit_depth,
        first_codeunit,
        last_codeunit,
        bsr_convention: start.bsr as u16,
        newline_convention: start.newline as u16,
        max_lookbehind: cb.max_lookbehind as u16,
        minlength: 0,
        top_bracket: cb.bracount as u16,
        top_backref: cb.top_backref as u16,
        name_entry_size: cb.name_entry_size,
        name_count: names as u16,
        optimization_flags: start.optim_flags,
        // The caller sets the sizes and the magic number.
        ..Header::default()
    };

    if start.optim_flags & PCRE2_OPTIM_START_OPTIMIZE != 0 {
        // The study finds the least length of a match and the code units
        // that can start one. Broken code is an internal error, as in the
        // original. No memory for the lists of the groups that its scans
        // are inside gives the error of the other lists of the compiler.
        let re = RealCode {
            header: &header,
            tables: cb.tables,
            name_table,
            char_lists,
            code,
        };
        header = match crate::study::study(re) {
            Ok(studied) => studied,
            Err(crate::study::STUDY_NO_MEMORY) => return Err(CompileError::new(ERR21, 0)),
            Err(_) => return Err(CompileError::new(ERR31, 0)),
        };
        // A map of starting code units implies a length of one or more.
        if header.flags & PCRE2_FIRSTMAPSET != 0 && minminlength == 0 {
            minminlength = 1;
        }
        // The length that the first and the required code unit imply
        // stands when the study found less or nothing.
        header.minlength = header.minlength.max(minminlength);
    }

    Ok(header)
}

#[cfg(test)]
mod tests {
    use super::test_support::with_small_stack;
    use super::*;
    use crate::internal::{OP_CHAR, OP_KET, OP_POSPLUS, PCRE2_OPTIMIZATION_ALL};
    use crate::memory::tests::Recorder;
    use std::sync::{Arc, Mutex};

    fn start(pattern: &[u8], options: u32) -> Result<Start, CompileError> {
        pattern_start(pattern, options, &CompileContext::new())
    }

    fn start_with_extra(pattern: &[u8], options: u32, extra: u32) -> Result<Start, CompileError> {
        let mut context = CompileContext::new();
        context.set_compile_extra_options(extra);
        pattern_start(pattern, options, &context)
    }

    fn error(code: i32, offset: usize) -> Result<Start, CompileError> {
        Err(CompileError::new(code, offset))
    }

    #[test]
    fn plain_pattern_takes_everything_from_the_context() {
        let found = start(b"abc", PCRE2_CASELESS).unwrap();
        assert_eq!(
            found,
            Start {
                options: PCRE2_CASELESS,
                external_options: PCRE2_CASELESS,
                xoptions: 0,
                setflags: 0,
                limit_heap: u32::MAX,
                limit_match: u32::MAX,
                limit_depth: u32::MAX,
                bsr: PCRE2_BSR_UNICODE,
                newline: PCRE2_NEWLINE_LF,
                optim_flags: PCRE2_OPTIMIZATION_ALL,
                skipatstart: 0,
                utf: false,
            }
        );

        let mut context = CompileContext::new();
        context.set_bsr(PCRE2_BSR_ANYCRLF);
        context.set_newline(PCRE2_NEWLINE_CRLF);
        context.set_optimize(PCRE2_DOTSTAR_ANCHOR_OFF);
        let found = pattern_start(b"", 0, &context).unwrap();
        assert_eq!(found.bsr, PCRE2_BSR_ANYCRLF);
        assert_eq!(found.newline, PCRE2_NEWLINE_CRLF);
        assert_eq!(
            found.optim_flags,
            PCRE2_OPTIM_AUTO_POSSESS | PCRE2_OPTIM_START_OPTIMIZE
        );
    }

    #[test]
    fn unknown_option_bits_are_refused() {
        assert_eq!(start(b"a", 0x1000_0000), error(ERR17, 0));
        assert_eq!(start_with_extra(b"a", 0, 0x0002_0000), error(ERR17, 0));
        // Every defined bit is accepted. The bits that exclude others are
        // left out.
        let exclusive = PCRE2_LITERAL | PCRE2_NEVER_UTF | PCRE2_NEVER_UCP;
        assert!(start(b"a", PUBLIC_COMPILE_OPTIONS & !exclusive).is_ok());
        assert!(start_with_extra(
            b"a",
            PCRE2_UTF,
            PUBLIC_COMPILE_EXTRA_OPTIONS & !PCRE2_EXTRA_CASELESS_RESTRICT
        )
        .is_ok());
    }

    #[test]
    fn literal_allows_few_other_options() {
        assert!(start(b"a", PCRE2_LITERAL | PCRE2_CASELESS | PCRE2_ANCHORED).is_ok());
        assert_eq!(start(b"a", PCRE2_LITERAL | PCRE2_DOTALL), error(ERR92, 0));
        assert_eq!(
            start_with_extra(b"a", PCRE2_LITERAL, PCRE2_EXTRA_ALT_BSUX),
            error(ERR92, 0)
        );
        assert!(start_with_extra(b"a", PCRE2_LITERAL, PCRE2_EXTRA_MATCH_WORD).is_ok());
        // Pattern-start items are text in a literal pattern.
        let found = start(b"(*CRLF)a", PCRE2_LITERAL).unwrap();
        assert_eq!((found.skipatstart, found.newline), (0, PCRE2_NEWLINE_LF));
    }

    #[test]
    fn pattern_length_is_limited_by_the_context() {
        let mut context = CompileContext::new();
        context.set_max_pattern_length(3);
        assert!(pattern_start(b"abc", 0, &context).is_ok());
        assert_eq!(pattern_start(b"abcd", 0, &context), error(ERR88, 0));
    }

    #[test]
    fn options_that_disable_optimizations_clear_their_flags() {
        let found = start(b"a", PCRE2_NO_AUTO_POSSESS | PCRE2_NO_START_OPTIMIZE).unwrap();
        assert_eq!(found.optim_flags, PCRE2_OPTIM_DOTSTAR_ANCHOR);
        let found = start(b"(*NO_DOTSTAR_ANCHOR)(*NO_START_OPT)a", 0).unwrap();
        assert_eq!(found.optim_flags, PCRE2_OPTIM_AUTO_POSSESS);
        assert_eq!(
            found.external_options,
            PCRE2_NO_DOTSTAR_ANCHOR | PCRE2_NO_START_OPTIMIZE
        );
        let found = start(b"(*NO_AUTO_POSSESS)", 0).unwrap();
        assert_eq!(found.external_options, PCRE2_NO_AUTO_POSSESS);
        assert_eq!(found.skipatstart, 18);
    }

    #[test]
    fn pattern_start_items_set_options_flags_and_conventions() {
        let found = start(
            b"(*UTF8)(*UCP)(*NOTEMPTY)(*NO_JIT)(*ANYCRLF)(*BSR_ANYCRLF)x",
            0,
        )
        .unwrap();
        assert_eq!(found.external_options, PCRE2_UTF | PCRE2_UCP);
        assert!(found.utf);
        assert_eq!(
            found.setflags,
            PCRE2_NOTEMPTY_SET | PCRE2_NOJIT | PCRE2_NL_SET | PCRE2_BSR_SET
        );
        assert_eq!(found.newline, PCRE2_NEWLINE_ANYCRLF);
        assert_eq!(found.bsr, PCRE2_BSR_ANYCRLF);
        assert_eq!(found.skipatstart, 57);

        let found = start(b"(*NOTEMPTY_ATSTART)(*CR)(*LF)(*NUL)(*ANY)(*CRLF)", 0).unwrap();
        assert_eq!(found.setflags, PCRE2_NE_ATST_SET | PCRE2_NL_SET);
        assert_eq!(found.newline, PCRE2_NEWLINE_CRLF);

        // php-pcre: 10.44 has no (*CASELESS_RESTRICT), so the items end
        // before it.
        let found = start(b"(*UTF)(*BSR_UNICODE)(*CASELESS_RESTRICT)", 0).unwrap();
        assert_eq!(found.xoptions, 0);
        assert_eq!(found.bsr, PCRE2_BSR_UNICODE);
        assert_eq!(found.skipatstart, 20);
    }

    #[test]
    fn items_end_at_the_first_unknown_one() {
        let found = start(b"(*CR)(*BOGUS)(*LF)", 0).unwrap();
        assert_eq!((found.skipatstart, found.newline), (5, PCRE2_NEWLINE_CR));
        for pattern in [&b"(*"[..], b"(", b"(*CR", b"(*cr)", b"x(*CR)", b"(*UTF16)"] {
            assert_eq!(start(pattern, 0).unwrap().skipatstart, 0);
        }
    }

    #[test]
    fn limits_are_read_as_numbers() {
        let found = start(b"(*LIMIT_MATCH=12)(*LIMIT_HEAP=0)(*LIMIT_DEPTH=5)a", 0).unwrap();
        assert_eq!(
            (found.limit_match, found.limit_heap, found.limit_depth),
            (12, 0, 5)
        );
        assert_eq!(found.skipatstart, 48);
        let found = start(b"(*LIMIT_RECURSION=4294967289)", 0).unwrap();
        assert_eq!(found.limit_depth, 4_294_967_289);
        assert_eq!(found.setflags, 0);
    }

    #[test]
    fn malformed_limits_are_reported_at_the_offending_character() {
        assert_eq!(start(b"(*LIMIT_MATCH=12bc)abc", 0), error(ERR60, 16));
        assert_eq!(start(b"(*LIMIT_MATCH=)abc", 0), error(ERR60, 14));
        assert_eq!(start(b"(*LIMIT_MATCH=12", 0), error(ERR60, 16));
        assert_eq!(start(b"(*LIMIT_HEAP=", 0), error(ERR60, 13));
        // The number stops growing before it overflows, and the digit that
        // is left is no closing parenthesis.
        assert_eq!(start(b"(*LIMIT_MATCH=4294967290)", 0), error(ERR60, 23));
        assert_eq!(start(b"(*LIMIT_MATCH=99999999999)", 0), error(ERR60, 23));
        assert_eq!(start(b"(*CR)(*LIMIT_DEPTH=x)", 0), error(ERR60, 19));
    }

    #[test]
    fn utf_and_ucp_can_be_locked_out() {
        assert_eq!(start(b"abc", PCRE2_UTF | PCRE2_NEVER_UTF), error(ERR74, 0));
        assert_eq!(start(b"(*UTF)abc", PCRE2_NEVER_UTF), error(ERR74, 6));
        assert_eq!(
            start(b"abc", PCRE2_MATCH_INVALID_UTF | PCRE2_NEVER_UTF),
            error(ERR74, 0)
        );
        assert_eq!(start(b"(*UCP)abc", PCRE2_NEVER_UCP), error(ERR75, 6));
        assert_eq!(start(b"abc", PCRE2_UCP | PCRE2_NEVER_UCP), error(ERR75, 0));
        assert!(start(b"abc", PCRE2_NEVER_UTF | PCRE2_NEVER_UCP).is_ok());
    }

    #[test]
    #[ignore = "php-pcre: the 10.44 parser refuses (*TURKISH_CASING) (newer than 10.44)"]
    fn turkish_casing_needs_utf_and_excludes_caseless_restrict() {
        let turkish = PCRE2_EXTRA_TURKISH_CASING;
        assert_eq!(start_with_extra(b"a", 0, turkish), error(ERR104, 0));
        assert_eq!(start_with_extra(b"a", PCRE2_UCP, turkish), error(ERR105, 0));
        assert!(start_with_extra(b"a", PCRE2_UTF, turkish).is_ok());
        assert_eq!(
            start_with_extra(b"a", PCRE2_UTF, turkish | PCRE2_EXTRA_CASELESS_RESTRICT),
            error(ERR106, 0)
        );
        assert_eq!(start(b"(*TURKISH_CASING)a", 0), error(ERR104, 17));
        assert_eq!(
            start(b"(*UTF)(*TURKISH_CASING)(*CASELESS_RESTRICT)a", 0),
            error(ERR106, 43)
        );
    }

    #[test]
    fn checks_run_in_the_order_of_the_original() {
        let turkish = PCRE2_EXTRA_TURKISH_CASING;
        let restrict = PCRE2_EXTRA_CASELESS_RESTRICT;
        let mut short = CompileContext::new();
        short.set_max_pattern_length(0);
        let mut three = CompileContext::new();
        three.set_max_pattern_length(3);

        // Unknown bits, then the literal rule, then the length.
        assert_eq!(start(b"a", PCRE2_LITERAL | 0x1000_0000), error(ERR17, 0));
        assert_eq!(pattern_start(b"a", 0x1000_0000, &short), error(ERR17, 0));
        assert_eq!(
            pattern_start(b"a", PCRE2_LITERAL | PCRE2_DOTALL, &short),
            error(ERR92, 0)
        );
        assert_eq!(
            pattern_start(b"(*LIMIT_MATCH=x)", 0, &three),
            error(ERR88, 0)
        );
        // The items of the pattern, then UTF, UCP and the casing rules.
        assert_eq!(
            start(b"(*UTF)(*LIMIT_MATCH=x)", PCRE2_NEVER_UTF),
            error(ERR60, 20)
        );
        assert_eq!(
            start(
                b"a",
                PCRE2_UTF | PCRE2_NEVER_UTF | PCRE2_UCP | PCRE2_NEVER_UCP
            ),
            error(ERR74, 0)
        );
        assert_eq!(
            start_with_extra(b"(*UCP)a", PCRE2_NEVER_UCP, turkish),
            error(ERR75, 6)
        );
        assert_eq!(
            start_with_extra(b"a", 0, turkish | restrict),
            error(ERR104, 0)
        );
        assert_eq!(
            start_with_extra(b"a", PCRE2_UCP, turkish | restrict),
            error(ERR105, 0)
        );
    }

    #[test]
    fn option_masks_have_the_bits_of_the_original() {
        assert_eq!(PUBLIC_COMPILE_OPTIONS, 0xefff_ffff);
        assert_eq!(PUBLIC_LITERAL_COMPILE_OPTIONS, 0xe689_010c);
        assert_eq!(PUBLIC_COMPILE_EXTRA_OPTIONS, 0x0001_ffff);
        assert_eq!(PUBLIC_LITERAL_COMPILE_EXTRA_OPTIONS, 0x0001_008c);
    }

    #[test]
    fn every_newline_item_sets_its_convention() {
        let mut context = CompileContext::new();
        context.set_newline(PCRE2_NEWLINE_ANYCRLF);
        for (pattern, newline) in [
            (&b"(*CR)"[..], PCRE2_NEWLINE_CR),
            (b"(*LF)", PCRE2_NEWLINE_LF),
            (b"(*CRLF)", PCRE2_NEWLINE_CRLF),
            (b"(*ANY)", PCRE2_NEWLINE_ANY),
            (b"(*NUL)", PCRE2_NEWLINE_NUL),
            (b"(*ANYCRLF)", PCRE2_NEWLINE_ANYCRLF),
            (b"", PCRE2_NEWLINE_ANYCRLF),
        ] {
            let found = pattern_start(pattern, 0, &context).unwrap();
            assert_eq!(found.newline, newline);
            assert_eq!(found.skipatstart, pattern.len());
        }
    }

    #[test]
    fn single_optimization_options_clear_single_flags() {
        let found = start(b"a", PCRE2_NO_DOTSTAR_ANCHOR).unwrap();
        assert_eq!(
            found.optim_flags,
            PCRE2_OPTIM_AUTO_POSSESS | PCRE2_OPTIM_START_OPTIMIZE
        );
        let found = start(b"(*NO_START_OPT)", 0).unwrap();
        assert_eq!(
            found.optim_flags,
            PCRE2_OPTIM_AUTO_POSSESS | PCRE2_OPTIM_DOTSTAR_ANCHOR
        );
        assert_eq!(found.external_options, PCRE2_NO_START_OPTIMIZE);
    }

    #[test]
    fn implied_utf_is_kept_in_the_options_of_the_caller() {
        let found = start(b"a", PCRE2_MATCH_INVALID_UTF).unwrap();
        assert_eq!(found.options, PCRE2_MATCH_INVALID_UTF | PCRE2_UTF);
        let found = start(b"(*UTF)a", 0).unwrap();
        assert_eq!(found.options, 0);
        assert_eq!(found.external_options, PCRE2_UTF);
    }

    #[test]
    fn utf_pattern_must_be_a_valid_utf_string() {
        assert!(start(b"\xc3\xa9", PCRE2_UTF).is_ok());
        assert_eq!(start(b"a\xff", PCRE2_UTF), error(PCRE2_ERROR_UTF8_ERR21, 1));
        assert_eq!(start(b"ab\xc3", PCRE2_UTF), error(PCRE2_ERROR_UTF8_ERR1, 2));
        // The whole pattern is checked, with the items at its start, and
        // the check comes before the lockout of UCP.
        assert_eq!(
            start(b"(*UTF)\xff", PCRE2_UCP | PCRE2_NEVER_UCP),
            error(PCRE2_ERROR_UTF8_ERR21, 6)
        );
        assert_eq!(
            start(b"\xc3\xa9", PCRE2_MATCH_INVALID_UTF),
            start(b"\xc3\xa9", PCRE2_UTF | PCRE2_MATCH_INVALID_UTF)
        );
        assert_eq!(
            start(b"\xff", PCRE2_MATCH_INVALID_UTF),
            error(PCRE2_ERROR_UTF8_ERR21, 0)
        );
        // The lockout of UTF comes first, and no check means no error.
        assert_eq!(start(b"\xff", PCRE2_UTF | PCRE2_NEVER_UTF), error(ERR74, 0));
        assert!(start(b"\xff", PCRE2_UTF | PCRE2_NO_UTF_CHECK).is_ok());
        assert!(start(b"\xff", 0).is_ok());
    }

    #[test]
    fn compile_reports_start_errors_and_gives_the_code() {
        assert_eq!(
            compile(b"(*LIMIT_MATCH=x)", 0, None).unwrap_err(),
            CompileError::new(PCRE2_ERROR_VERB_UNKNOWN, 14)
        );
        let code = compile(b"abc", 0, None).unwrap();
        assert_eq!(
            code.real_code().code,
            [OP_BRA, 0, 9, OP_CHAR, b'a', OP_CHAR, b'b', OP_CHAR, b'c', OP_KET, 0, 9, OP_END]
        );
        let mut context = CompileContext::new();
        context.set_max_pattern_length(1);
        assert_eq!(
            compile(b"abc", 0, Some(&context)).unwrap_err(),
            CompileError::new(PCRE2_ERROR_PATTERN_STRING_TOO_LONG, 0)
        );
    }

    #[test]
    fn deep_nesting_has_the_limits_of_the_original() {
        let mut context = CompileContext::new();
        context.set_parens_nest_limit(100_000);
        let nested = |open: &[u8], close: &[u8], count: usize| {
            let pattern = [open.repeat(count), b"a".to_vec(), close.repeat(count)].concat();
            compile(&pattern, 0, Some(&context)).map(|code| code.real_code().code.len())
        };
        // The workspace of the code generator has room for the starts of
        // 1179 nested capture groups, like in the original.
        assert_eq!(nested(b"(", b")", 1179), Ok(8 * 1179 + 9));
        assert_eq!(nested(b"(", b")", 1180), Err(CompileError::new(ERR86, 0)));
        assert_eq!(nested(b"(", b")", 60_000), Err(CompileError::new(ERR86, 0)));
        assert!(nested(b"(?(?=a)", b")", 900).is_ok());
        assert!(nested(b"(?>", b")+", 1500).is_ok());
        // The depth of the parser itself has the limit of the caller only.
        let open = b"(".repeat(65_535);
        assert_eq!(
            compile(&open, 0, Some(&context)).unwrap_err(),
            CompileError::new(ERR14, 65_535)
        );
    }

    #[test]
    #[cfg_attr(target_family = "wasm", ignore = "no threads in wasm")]
    fn deep_nesting_fits_a_stack_of_one_megabyte() {
        let run = |open: &'static [u8], depth: usize, limit: u32| {
            std::thread::Builder::new()
                .stack_size(1 << 20)
                .spawn(move || {
                    let pattern = [open.repeat(depth), b"a".to_vec(), b")".repeat(depth)].concat();
                    let mut context = CompileContext::new();
                    context.set_parens_nest_limit(limit);
                    compile(&pattern, 0, Some(&context))
                        .map(|_| ())
                        .map_err(|e| e.code)
                })
                .unwrap()
                .join()
                .unwrap()
        };
        assert_eq!(run(b"(*asr:", 250, 250), Ok(()));
        // The values of the original, read from its library.
        assert_eq!(run(b"(?>", 1960, 100_000), Ok(()));
        assert_eq!(run(b"(?>", 1966, 100_000), Err(ERR86));
        assert_eq!(run(b"(", 1179, 100_000), Ok(()));
        assert_eq!(run(b"(", 1180, 100_000), Err(ERR86));
        // More open groups than their count of 16 bits has room for.
        assert_eq!(run(b"(", 65536, 100_000), Err(ERR97));
        assert_eq!(run(b"(?:", 65536, 100_000), Err(ERR84));
        // The count wraps as in the original, so that 65536 atomic groups
        // pass the parser as balanced and their closings do not. 65535
        // fill the workspace of the code generator.
        assert_eq!(run(b"(?>", 65536, 100_000), Err(ERR22));
        assert_eq!(run(b"(?>", 65535, 100_000), Err(ERR86));
        assert_eq!(run(b"(?<=", 65536, 100_000), Err(ERR22));
    }

    /// Compiles a pattern of ASCII characters in one width on a small
    /// stack. Returns the length of the code.
    fn on_small_stack<U: CodeUnit>(pattern: Vec<u8>) -> Result<usize, i32> {
        with_small_stack(move || {
            let units: Vec<U> = pattern.iter().map(|&c| U::from_u32(c.into())).collect();
            let mut context = CompileContext::new();
            context.set_parens_nest_limit(100_000);
            compile(&units, 0, Some(&context))
                .map(|code| code.real_code().code.len())
                .map_err(|e| e.code)
        })
    }

    /// `count` groups inside one another around one character.
    fn nested(open: &[u8], close: &[u8], count: usize) -> Vec<u8> {
        [open.repeat(count), b"a".to_vec(), close.repeat(count)].concat()
    }

    /// The deepest atomic groups that the workspace of the code generator
    /// has room for, and the length of their code. The depths are the ones
    /// of the original, read from its libraries.
    fn deepest<U: CodeUnit>() -> (usize, usize) {
        if U::LINK_SIZE == 2 {
            (1964, 6 * 1964 + 9)
        } else {
            (1448, 4 * 1448 + 7)
        }
    }

    fn deep_nesting_takes_no_stack<U: CodeUnit>() {
        let run =
            |open: &[u8], close: &[u8], count| on_small_stack::<U>(nested(open, close, count));
        let (most, length) = deepest::<U>();
        assert_eq!(run(b"(?>", b")", most), Ok(length));
        assert_eq!(run(b"(?>", b")", most + 1), Err(ERR86));
        // The generator gives up when its workspace is full.
        for open in [&b"("[..], b"(?>", b"(?=", b"(?<=", b"(?(?=a)"] {
            assert_eq!(run(open, b")", 2000), Err(ERR86), "{open:?}");
        }
        assert!(run(b"(", b")", 900).is_ok());
        assert!(run(b"(?(?=a)", b")", 1400).is_ok());
        assert!(run(b"(?>b|", b"|c)", 1400).is_ok());
        assert!(run(b"(?<=", b")", 1400).is_ok());
        assert!(run(b"(*sr:", b")", 1400).is_ok());
    }

    #[test]
    fn deep_nesting_takes_no_stack_of_the_caller() {
        deep_nesting_takes_no_stack::<u8>();
        deep_nesting_takes_no_stack::<u16>();
        deep_nesting_takes_no_stack::<u32>();
    }

    fn deep_repeats_take_no_stack<U: CodeUnit>() {
        let run =
            |open: &[u8], close: &[u8], count| on_small_stack::<U>(nested(open, close, count));
        // A repeat works on the group before it, which is complete then.
        for close in [
            &b")+"[..],
            b")*",
            b")?",
            b")+?",
            b")*+",
            b"){1,}",
            b"){0,1}",
        ] {
            assert!(run(b"(?>", close, 1400).is_ok(), "{close:?}");
            assert!(run(b"(", close, 900).is_ok(), "{close:?}");
            assert_eq!(run(b"(?>", close, 2000), Err(ERR86), "{close:?}");
        }
        // Copies of a group double the code with each level, and the code
        // nests deeper than the pattern.
        let copies = |open: &[u8], close: &[u8], count| {
            let inside = nested(open, close, count);
            on_small_stack::<U>([b"(?>".repeat(40), inside, b")".repeat(40)].concat())
        };
        assert!(copies(b"(?:", b"){2}", 10).is_ok());
        assert!(copies(b"(", b"){1,2}", 8).is_ok());
        assert!(copies(b"(?:", b"){2,}+", 8).is_ok());
        assert_eq!(copies(b"(?:", b"){2}", 30), Err(ERR20));
        assert!(copies(b"(?:", b"?){0,999}", 1).is_ok());
    }

    #[test]
    fn deep_repeats_of_groups_take_no_stack_of_the_caller() {
        deep_repeats_take_no_stack::<u8>();
        deep_repeats_take_no_stack::<u16>();
        deep_repeats_take_no_stack::<u32>();
    }

    /// What the study finds for a pattern of ASCII characters in one width,
    /// compiled on a small stack. It is the least length of a match and
    /// whether the pattern has a map of its start.
    fn study_on_small_stack<U: CodeUnit>(pattern: Vec<u8>) -> Result<(u16, bool), i32> {
        with_small_stack(move || {
            let units: Vec<U> = pattern.iter().map(|&c| U::from_u32(c.into())).collect();
            let mut context = CompileContext::new();
            context.set_parens_nest_limit(100_000);
            compile(&units, 0, Some(&context))
                .map(|code| {
                    let re = code.real_code();
                    (re.minlength, re.flags & PCRE2_FIRSTMAPSET != 0)
                })
                .map_err(|e| e.code)
        })
    }

    /// `count` groups in a row. Each has `a` and what `link` gives for the
    /// number of the group after it. The last one has `a` alone.
    fn chain(start: &[u8], count: usize, link: impl Fn(usize) -> String) -> Vec<u8> {
        let mut pattern = start.to_vec();
        for group in 1..count {
            pattern.extend(format!("(a{})", link(group + 1)).bytes());
        }
        pattern.extend(b"(a)");
        pattern
    }

    /// The results are the ones of the original, read from its libraries.
    fn deep_study_takes_no_stack<U: CodeUnit>() {
        let run = study_on_small_stack::<U>;

        // Each group calls the next one, so the scan of the least length
        // follows the calls to the last group. After a thousand scans of
        // groups it gives up, and the required code unit gives the length.
        let call = |next: usize| format!("(?{next})");
        assert_eq!(run(chain(b"(?1)", 10, call)), Ok((65, false)));
        assert_eq!(run(chain(b"", 10, call)), Ok((55, false)));
        assert_eq!(run(chain(b"(?1)", 1000, call)), Ok((1, false)));
        assert_eq!(run(chain(b"", 3000, call)), Ok((2, false)));
        let wrapped = nested(b"(?>", b")", 40);
        let wrapped = [&wrapped[..120], &chain(b"(?1)", 600, call), &wrapped[121..]].concat();
        assert_eq!(run(wrapped), Ok((1, false)));
        assert_eq!(run(b"(?1)(a(?2)|b)(c(?1)|d)x".to_vec()), Ok((4, false)));

        // A back reference has the length of its group. The group may
        // come after it and have a reference to the group after itself.
        let back = |next: usize| format!("\\{next}");
        assert_eq!(run(chain(b"", 10, back)), Ok((55, false)));
        assert_eq!(run(chain(b"", 128, back)), Ok((520, false)));
        let both = |next: usize| format!("\\{next}(?{next})");
        assert_eq!(run(chain(b"(?1)", 10, both)), Ok((3059, false)));
        assert_eq!(run(chain(b"(?1)", 128, both)), Ok((1, false)));
        // References by a name of two groups, each to the next name.
        let named = |count: usize| {
            let mut pattern = b"(?J)".to_vec();
            for n in 1..count {
                let next = n + 1;
                let pair = format!("(?<n{n}>a\\k<n{next}>)(?<n{n}>bb\\k<n{next}>)");
                pattern.extend(pair.bytes());
            }
            pattern.extend(format!("(?<n{count}>a)(?<n{count}>bb)").bytes());
            pattern
        };
        assert_eq!(run(named(2)), Ok((8, false)));
        assert_eq!(run(named(64)), Ok((2, false)));

        // Groups inside one another. The scan for the map of the start
        // gives up at the thousandth group and the one for the least
        // length after it.
        assert_eq!(run(nested(b"(?>b|", b")", 999)), Ok((1, true)));
        assert_eq!(run(nested(b"(?>b|", b")", 1000)), Ok((1, false)));
        assert_eq!(run(nested(b"(?>b|", b")", 1001)), Ok((0, false)));
        assert_eq!(run(nested(b"(?>b|", b")", 1400)), Ok((0, false)));
        assert_eq!(run(nested(b"(?(?=a)", b"|b)", 1000)), Ok((1, false)));
        assert_eq!(run(nested(b"(?(?=a)", b"|b)", 1001)), Ok((0, false)));
        assert_eq!(run(nested(b"(b|", b")", 900)), Ok((1, true)));
        assert_eq!(run(nested(b"(", b")", 900)), Ok((1, false)));
        // Groups that may be skipped, with what follows them.
        let optional = |close: &[u8], count| [nested(b"(?>", close, count), b"z".to_vec()].concat();
        assert_eq!(run(optional(b")?", 999)), Ok((1, true)));
        assert_eq!(run(optional(b")?", 1000)), Ok((1, false)));
        assert_eq!(run(optional(b")??", 999)), Ok((1, true)));
        assert_eq!(run(optional(b")*", 1400)), Ok((1, false)));
        // Many groups in a row count like groups inside one another.
        assert_eq!(
            run([b"(?:a|b)?".repeat(999), b"c".to_vec()].concat()),
            Ok((1, true))
        );
        assert_eq!(
            run([b"(?:a|b)?".repeat(1000), b"c".to_vec()].concat()),
            Ok((1, false))
        );
        assert_eq!(run(b"(a)".repeat(1100)), Ok((2, false)));

        // Nested copies of a repeated group take the scans deeper than
        // the nesting of the pattern.
        assert_eq!(run(nested(b"(?:", b"){2}", 8)), Ok((256, false)));
        assert_eq!(run(nested(b"(?:", b"){2}", 10)), Ok((2, false)));
        assert_eq!(run(b"(?:a?){0,999}b".to_vec()), Ok((1, false)));
    }

    #[test]
    fn deep_study_takes_no_stack_of_the_caller() {
        deep_study_takes_no_stack::<u8>();
        deep_study_takes_no_stack::<u16>();
        deep_study_takes_no_stack::<u32>();
    }

    #[test]
    fn deep_code_of_a_shallow_pattern_takes_no_stack() {
        // A repeat with a limit nests copies of its group in the code,
        // which the scans for the anchoring and the first code unit go
        // through. The pattern itself nests one group deep.
        for pattern in [
            &b"^(?:b|c){0,1500}c"[..],
            b"(?=(?:b){0,1500}c)",
            b"(?:.*b){0,1500}c",
            b"(?m)^(?:b|c){0,1500}c",
        ] {
            let pattern = pattern.to_vec();
            let here = compile(&pattern, 0, None).map(|code| code.header);
            let small = with_small_stack(move || compile(&pattern, 0, None).map(|c| c.header));
            let (here, small) = (here.unwrap(), small.unwrap());
            assert_eq!(
                (
                    here.flags,
                    here.first_codeunit,
                    here.overall_options,
                    here.minlength
                ),
                (
                    small.flags,
                    small.first_codeunit,
                    small.overall_options,
                    small.minlength
                )
            );
        }
    }

    #[test]
    fn passes_find_the_same_at_every_depth_of_nesting() {
        let inside = |open: &str, middle: &str, depth: usize| {
            [&open.repeat(depth), middle, &")".repeat(depth)].concat()
        };
        let re = |pattern: String| compile(pattern.as_bytes(), 0, None).expect(&pattern);
        // The depths go past the fixed places of the stacks of the passes.
        // The original finds the same, as its library tells.
        for depth in 1..=20 {
            // The least length, with a group that a reference leads to.
            let code = re(inside("(", "ab", depth) + r"\1");
            assert_eq!(code.header.minlength, 4, "{depth}");

            // The map of the code units that start a match.
            let code = re(inside("(?:", "[ab]", depth) + "c");
            let mut map = [0; 32];
            map[usize::from(b'a') / 8] = 0b110;
            assert_ne!(code.header.flags & PCRE2_FIRSTMAPSET, 0, "{depth}");
            assert_eq!(code.header.start_bitmap, map, "{depth}");

            // The anchoring, through groups and through a row of branches
            // that start with one.
            let code = re(inside("(", "^a", depth));
            assert_ne!(code.header.overall_options & PCRE2_ANCHORED, 0, "{depth}");
            let branches = vec!["(^a)"; depth].join("|");
            let code = re(branches.clone());
            assert_ne!(code.header.overall_options & PCRE2_ANCHORED, 0, "{depth}");
            let code = re(format!("(?m){branches}"));
            assert_ne!(code.header.flags & PCRE2_STARTLINE, 0, "{depth}");

            // The code unit that the assertions at the start require.
            let code = re(inside("(?=", "a", depth) + r"\w");
            assert_ne!(code.header.flags & PCRE2_FIRSTSET, 0, "{depth}");
            assert_eq!(code.header.first_codeunit, u32::from(b'a'), "{depth}");

            // The length of a lookbehind.
            let code = re(format!("(?<={})c", inside("(", "ab", depth)));
            assert_eq!(code.header.max_lookbehind, 2, "{depth}");

            // A repeat becomes possessive when no group of a row of
            // optional ones can start with its character.
            let code = re(format!("a+{}c", "(?:b)?".repeat(depth)));
            assert_eq!(
                code.real_code().code[1 + <u8 as CodeUnit>::LINK_SIZE],
                OP_POSPLUS,
                "{depth}"
            );
        }
    }

    #[test]
    fn long_chain_of_calls_inside_groups_is_measured() {
        // Each group calls the next one, inside groups of its own.
        let chain = |count: usize, wrap: usize| {
            let mut pattern = b"(?<=(?1))".to_vec();
            for group in 1..=count {
                pattern.push(b'(');
                pattern.extend(b"(?:".repeat(wrap));
                pattern.push(b'a');
                if group < count {
                    pattern.extend(format!("(?{})", group + 1).bytes());
                }
                pattern.extend(b")".repeat(wrap + 1));
            }
            compile(&pattern, 0, None).map(|code| code.real_code().max_lookbehind)
        };
        // The values of the original, read from its library. The test of
        // the chain without the groups around each call is with the check
        // of lookbehinds.
        assert_eq!(chain(400, 4), Ok(400));
        assert_eq!(chain(401, 4), Err(CompileError::new(ERR35, 0)));
    }

    #[test]
    fn class_with_cr_or_lf_marks_the_pattern() {
        let flags = |pattern: &[u8]| compile(pattern, 0, None).unwrap().header.flags;
        // The end of a range counts as well as its start.
        assert_ne!(flags(b"[\\x01-\\n]") & crate::internal::PCRE2_HASCRORLF, 0);
        assert_ne!(flags(b"[\\r-\\x20]") & crate::internal::PCRE2_HASCRORLF, 0);
        assert_eq!(
            flags(b"[\\x01-\\x09]") & crate::internal::PCRE2_HASCRORLF,
            0
        );
    }

    #[test]
    fn guard_of_the_caller_can_stop_a_deep_pattern() {
        let guarded = |pattern: &[u8], limit: u32| {
            let depths = Arc::new(Mutex::new(Vec::new()));
            let seen = Arc::clone(&depths);
            let mut context = CompileContext::new();
            context.set_compile_recursion_guard(Some(Arc::new(move |depth| {
                seen.lock().unwrap().push(depth);
                depth > limit
            })));
            let result = compile(pattern, 0, Some(&context)).map(|_| ());
            let depths = depths.lock().unwrap().clone();
            (result, depths)
        };
        // Both runs of the code generator call the guard for each group.
        assert_eq!(guarded(b"(a)(?:b)", 9), (Ok(()), vec![0, 1, 1, 0, 1, 1]));
        assert_eq!(guarded(b"(((a)))", 3).0, Ok(()));
        assert_eq!(
            guarded(b"(((a)))", 2),
            (Err(CompileError::new(ERR33, 0)), vec![0, 1, 2, 3])
        );
    }

    #[test]
    fn guard_runs_in_the_thread_of_the_caller() {
        // The whole compilation runs in the thread of the caller, however
        // deep the pattern nests, and the guard with it.
        let pattern = nested(b"(", b")", 200);
        let guarded = |limit: u32| {
            let caller = std::thread::current().id();
            let calls = Arc::new(Mutex::new(Vec::new()));
            let seen = Arc::clone(&calls);
            let mut context = CompileContext::new();
            context.set_compile_recursion_guard(Some(Arc::new(move |depth| {
                let here = std::thread::current().id() == caller;
                seen.lock().unwrap().push((depth, here));
                depth > limit
            })));
            let result = compile(&pattern, 0, Some(&context)).map(|_| ());
            let calls = calls.lock().unwrap().clone();
            (result, calls)
        };
        // Both runs of the code generator call the guard for each group
        // with its depth, like the original.
        let both: Vec<(u32, bool)> = (0..=200).chain(0..=200).map(|d| (d, true)).collect();
        assert_eq!(guarded(200), (Ok(()), both));
        let stopped: Vec<(u32, bool)> = (0..=151).map(|d| (d, true)).collect();
        assert_eq!(guarded(150), (Err(CompileError::new(ERR33, 0)), stopped));
    }

    /// The error of a compilation with extra options, as its code and offset.
    fn failure(pattern: &[u8], options: u32, extra: u32) -> (i32, usize) {
        let mut context = CompileContext::new();
        context.set_compile_extra_options(extra);
        let error = compile(pattern, options, Some(&context)).unwrap_err();
        (error.code, error.offset)
    }

    #[test]
    fn parser_gets_the_pattern_after_its_start_items() {
        // The options and the offset of the start items reach the parser.
        assert_eq!(failure(b"(*UTF)\\x{d800}", 0, 0), (173, 13));
        assert_eq!(failure(b"\\x{100}", 0, 0), (134, 6));
        assert_eq!(failure(b"\\j", 0, 0), (103, 1));
        // The extra options reach it too.
        let mut context = CompileContext::new();
        context.set_compile_extra_options(PCRE2_EXTRA_BAD_ESCAPE_IS_LITERAL);
        assert!(compile(b"\\j", 0, Some(&context)).is_ok());
    }

    #[test]
    fn options_of_the_caller_reach_the_parser() {
        // An empty class is a class with its option only.
        assert_eq!(failure(b"[]", 0, 0), (106, 2));
        assert!(compile(b"[]", PCRE2_ALLOW_EMPTY_CLASS, None).is_ok());
    }

    #[test]
    fn newline_of_the_pattern_ends_its_comments() {
        let extended = |pattern: &[u8]| failure(pattern, PCRE2_EXTENDED, 0);
        // The invalid escape is seen when the comment ends before it.
        assert_eq!(extended(b"#\n\\j\r"), (103, 3));
        assert_eq!(extended(b"(*ANY)#\x0b\\j\n"), (103, 9));
        for pattern in [
            &b"(*CR)#\n\\j\r"[..],
            b"(*NUL)#\n\\j\0",
            b"(*CRLF)#\n\\j\r\n",
            b"(*ANYCRLF)#\x0b\\j\n",
        ] {
            assert!(
                compile(pattern, PCRE2_EXTENDED, None).is_ok(),
                "{pattern:?}"
            );
        }
    }

    #[test]
    fn code_units_above_255_have_no_character_types() {
        // Tables in which 0x80, which stands for such units in the byte
        // view, is a lower case letter and a word character.
        let mut tables = crate::tables::DEFAULT_TABLES;
        tables[crate::internal::CTYPES_OFFSET + 0x80] = 0xff;
        let mut context = CompileContext::new();
        context.set_character_tables(Some(Tables::Shared(Arc::new(tables))));
        let error = |pattern: &str| {
            let units: Vec<u16> = pattern.encode_utf16().collect();
            compile(&units, 0, Some(&context)).err()
        };
        assert_eq!(error("(?<\u{416}>a)"), Some(CompileError::new(ERR62, 3)));
        assert_eq!(error("(*\u{416}a)"), Some(CompileError::new(ERR60, 2)));
        assert_eq!(
            error("(?<n>a)\\k<n\u{416}>"),
            Some(CompileError::new(ERR42, 11))
        );
    }

    // The results are the ones of the 16-bit and 32-bit libraries of the
    // original, in which a newline is a code unit of any value.
    #[test]
    fn wide_newline_ends_a_comment_in_extended_mode() {
        fn code_of<U: CodeUnit>(units: &[u32], options: u32) -> Vec<U> {
            let units: Vec<U> = units.iter().map(|&unit| U::from_u32(unit)).collect();
            let mut context = CompileContext::new();
            context.set_newline(PCRE2_NEWLINE_ANY);
            let code = compile(&units, options | PCRE2_EXTENDED, Some(&context));
            code.expect("a pattern").real_code().code.to_vec()
        }
        fn check<U: CodeUnit>() {
            let (a, b, hash, x) = (0x61, 0x62, 0x23, 0x78);
            for options in [0, PCRE2_UTF] {
                let plain = code_of::<U>(&[a, b], options);
                for newline in [0x0a, 0x85, 0x2028, 0x2029] {
                    let commented = code_of::<U>(&[a, hash, x, newline, b], options);
                    assert_eq!(commented, plain, "{newline:#x} in {} bits", U::WIDTH);
                }
                let commented = code_of::<U>(&[a, hash, x, 0x100, b], options);
                assert_eq!(commented, code_of::<U>(&[a], options));
            }
        }
        check::<u16>();
        check::<u32>();
    }

    /// Compiles a pattern of 8-bit text in a width with the memory
    /// functions of a test.
    fn recorded<U: CodeUnit>(
        pattern: &str,
        options: u32,
        memory: &Recorder,
    ) -> Result<Code<U, Recorder>, CompileError> {
        let pattern: Vec<U> = pattern.bytes().map(|c| U::from_u32(c.into())).collect();
        compile_in(&pattern, options, None, memory)
    }

    // The sizes of the block of the pattern and of the blocks of the first
    // run of the code generator are the ones of the original in
    // tests/original_memory.txt.
    #[test]
    fn pattern_is_one_block_of_the_size_of_the_original() {
        let memory = Recorder::default();
        let code = recorded::<u8>("(a)(b)c|d+", 0, &memory).expect("a pattern");
        assert_eq!(memory.take(), "+186");
        let plain = compile(b"(a)(b)c|d+", 0, None).expect("a pattern");
        let (re, expected) = (code.real_code(), plain.real_code());
        assert_eq!((re.blocksize, re.code_start), (186, 152));
        assert_eq!(*re.header, *expected.header);
        assert_eq!(re.code, expected.code);

        // A copy asks for the size of the block.
        let copy = code.copy().expect("a copy");
        assert_eq!(memory.take(), "+186");
        assert_eq!(copy.real_code().code, re.code);
        assert_ne!(copy.id(), code.id());
        drop(copy);
        drop(code);
        assert_eq!(memory.take(), "-186 -186");

        drop(recorded::<u16>("(a)(b)c|d+", 0, &memory));
        drop(recorded::<u32>("(a)(b)c|d+", 0, &memory));
        assert_eq!(memory.take(), "+202 -202 +252 -252");

        let names =
            |count: usize| -> String { (0..count).map(|i| format!("(?<n{i}>a)")).collect() };
        let utf = PCRE2_UTF;
        let cases = [
            (names(20), 0, 479, "+479"),
            ("a".repeat(1023), 0, 2205, "+2205"),
            ("(a)".repeat(127) + "(?<=b)", 0, 1440, "+1440"),
            ("[a-z\\d]+[^x]".to_string(), 0, 195, "+195"),
            ("[a-z]".to_string(), utf, 192, "+52 +192 -52"),
            (
                "[a-c\\x{100}-\\x{200}x]".to_string(),
                utf,
                201,
                "+68 +201 -68",
            ),
            (
                "[a-c][\\x{100}-\\x{200}x-z\\x{400}]".to_string(),
                utf,
                237,
                "+52 +68 +237 -52 -68",
            ),
            (
                "[a-f\\x{400}-\\x{410}k]".to_string(),
                utf | PCRE2_CASELESS,
                213,
                "+268 +213 -268",
            ),
            ("[^a]".to_string(), utf, 161, "+161"),
        ];
        for (pattern, options, size, events) in cases {
            let code = recorded::<u8>(&pattern, options, &memory).expect("a pattern");
            assert_eq!(memory.take(), events, "{pattern}");
            // The block ends with the code, which may be shorter than the
            // first run of the code generator counted.
            let re = code.real_code();
            assert!(re.blocksize <= size, "{pattern}");
            let parts = re.name_table.len() + re.char_lists.len() + re.code.len();
            assert_eq!(re.blocksize as usize, REAL_CODE_SIZE + parts, "{pattern}");
            drop(code);
            assert_eq!(memory.take(), format!("-{size}"), "{pattern}");
        }
    }

    #[test]
    fn failed_request_of_the_block_is_the_error_of_the_original() {
        let memory = Recorder {
            budget: Some(0),
            ..Recorder::default()
        };
        assert_eq!(
            recorded::<u8>("(a)(b)c|d+", 0, &memory).err(),
            Some(CompileError::new(ERR21, 0))
        );
        assert_eq!(memory.take(), "+186!");

        // A copy without memory is no copy.
        let memory = Recorder {
            budget: Some(1),
            ..Recorder::default()
        };
        let code = recorded::<u8>("(a)(b)c|d+", 0, &memory).expect("a pattern");
        assert!(code.copy().is_none());
        assert_eq!(memory.take(), "+186 +186!");
    }

    /// A run of the code generator that writes past its room stops at the
    /// next item with the error of its run.
    #[test]
    fn code_generator_stops_when_its_room_is_too_small() {
        let run = |room: usize, lengthrun: bool| {
            let mut cb = test_support::block(b"abc(d|e)+f", test_support::LF);
            test_support::parse_regex(0, 0, 0, &mut cb).expect("a parsed pattern");
            let mut room = vec![0u8; room];
            let mut data = Heap.chain::<u32>();
            let mut generator = Generator::new(&mut cb, &mut room, lengthrun, &mut data, &Heap);
            generator.put(0, OP_BRA);
            let result = generator.compile_regex(0, 0, 1);
            (result.err(), generator.overflow)
        };
        assert_eq!(run(100, true), (None, false));
        assert_eq!(run(100, false), (None, false));
        assert_eq!(run(4, true), (Some(ERR52), true));
        assert_eq!(run(4, false), (Some(ERR23), true));
    }
}
