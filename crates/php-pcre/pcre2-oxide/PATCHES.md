# pcre2-oxide in php-pcre

This is pcre2-oxide 0.1.5 from crates.io (checksum
`b81e62b1…`, `.cargo_vcs_info.json` sha1 `3fc13ce2`, path `crates/pcre2`),
vendored because php-pcre needs its pattern parser to behave as PCRE2 10.44's
does. php-src master bundles PCRE2 10.44 (`ext/pcre/pcre2lib`), and PHP
programs see the parser's behaviour through `preg_*` warnings such as
`Compilation failed: ... at offset N` and through `preg_last_error()`.
pcre2-oxide follows PCRE2 10.50, whose parser reports most errors one
character further on and accepts syntax that 10.44 refuses.

Every change is marked in the source with a comment that starts with
`php-pcre:`. The matcher, the compiler after the parser and everything
else are as published, apart from the Unicode tables, which are 10.44's,
and the changes of the matcher listed below. `Cargo.toml` gained
`publish = false` and a comment. The parser's error codes, offsets and
syntax are 10.44's, and so are two compile-time decisions that change what
matches (below). One of them brings back a 10.44 bug that 10.45 fixed,
because C PHP has it (8.5 on the system's 10.42, and master on the bundled
10.44).

The changes were checked against the C library: `ext/pcre/pcre2lib` of
php-src master built as a shared library, loaded by a C PHP built from master,
with `pcre.jit=0`. A seeded generator of random patterns ran under both (about
45,000 patterns, each without a modifier, with `u` and with `x`), and every
message and offset is the same.

These are notes for an upstream report. They have not been sent upstream.

## Error offsets

10.44 reports these errors at the character before the one that 10.50 names
(`FAILED_BACK`, or `ptr--` before `FAILED`):

| Error | Item | File |
|---|---|---|
| ERR22 unmatched closing parenthesis | `a)` | compile/parse.rs |
| ERR9 quantifier does not follow a repeatable item | `+`, `a**+` | compile/parse.rs |
| ERR15 reference to non-existent subpattern (the offset kept for it) | `\1`, `\g{2}` | compile/parse.rs |
| ERR94 invalid hyphen in option setting | `(?a-` | compile/parse.rs |
| ERR11 unrecognized character after (? or (?- | `(?y)` | compile/parse.rs |
| ERR8 range out of order in character class | `[z-a]` | compile/parse_class.rs |
| ERR12/ERR13 POSIX class outside a class | `[:alpha:]` | compile/parse_class.rs |
| ERR13 POSIX collating element in a class | `[[.a.]]` | compile/parse_class.rs |
| ERR7 escape sequence invalid in a class | `[\B]`, `[\R]`, `[\X]`, `[\k]` | compile/parse_class.rs |
| ERR3 unrecognized character follows \ | `\i` | compile/escape.rs |
| ERR55 missing opening brace after \o | `\o` at the end | compile/escape.rs |
| ERR28 assertion expected after (?( | `(?(?x` | compile/parse_cond.rs |

And these at the character itself, where 10.50 points after it:

| Error | Item | File |
|---|---|---|
| ERR44 subpattern name must not start with a digit | `(?<1a>` | compile/parse_name.rs |
| ERR82 callout string delimiter | `(?Cx)` | compile/parse_cond.rs |
| ERR29 digit expected after (?+ | `(?+)`, `(?+` | compile/parse_ref.rs |
| ERR64 / ERR67 non-octal or non-hex character in braces | `\o{8}`, `\x{g}` | compile/escape.rs |
| ERR68 \c must be followed by a printable ASCII character | `\c\x01` | compile/escape.rs |
| ERR73 surrogate in braces (checked at the closing brace) | `\x{d800}` with `u` | compile/escape.rs |
| ERR93 \N{U+dddd} in a non-UTF pattern | `\N{U+41}` | compile/escape.rs |
| ERR37 \N{ that is no quantifier (pointing after the N) | `\N{x` | compile/escape.rs |
| ERR57 \g{ without the closing brace (10.50: ERR119) | `\g{1,9` | compile/escape.rs |
| ERR61/ERR38 number too big (stop after the digit that overflows) | `(?99999)` | compile/escape.rs |
| ERR46 malformed \p | `\p{L` | compile/parse_ucp.rs |

## Syntax

| Item | 10.44 | 10.50 | File |
|---|---|---|---|
| `\x` with no hex digit after it | `\x00` | ERR67 | compile/escape.rs |
| `\k` in a class | ERR7 | a literal `k` | compile/parse_class.rs |
| `\N` in a class | refused later (ERR71) | ERR37 at once | compile/escape.rs |
| a hyphen after `\d`, `\s`, `\w`, `\p` or a POSIX class in a class, not before `]` | ERR50 at once | deferred | compile/parse_class.rs |
| `(?[...])`, Perl's extended class | ERR11 at the bracket | supported | compile/parse.rs |
| `(*scs:` / `(*scan_substring:` | ERR95 | supported | compile/parse_assert.rs |
| `(*alpha` at the end of the pattern | ERR95 | ERR14 | compile/parse_assert.rs |
| a non-atomic assertion as a condition | ERR98 | ERR28 | compile/parse_assert.rs |
| `(*CASELESS_RESTRICT)`, `(*TURKISH_CASING)` at the start | ERR60 | options | compile.rs |
| `(?R(...))`, `(?1(...))`, `(?&name(...))`: a list of groups after a call | ERR58 / ERR14 / ERR42 | supported | compile/parse_ref.rs |
| `(?&name` with something other than `)` after the name | ERR42 at it | ERR14 | compile/parse_ref.rs |
| `\p{` names: a `^` that does not follow the brace, a code unit outside `&`..`z`, a non-ASCII letter of the character tables after `\p` | read as part of the name, ERR47 | ERR46 | compile/parse_ucp.rs |
| `\p{` names that are new in Unicode 16 and 17 (`Garay`, `Todhri`, `InCB`, `IDS_Unary_Operator`, …, 29 in all) | ERR47 | supported | src/ucd (the tables below) |
| `\` and a number over `INT_MAX/10 - 1`, such as `\12345678901` | no reference: octal, then literal digits | ERR61 | compile/escape.rs |
| `\g<1`, `\g'3gh'`: a number without its closing delimiter | ERR57 at the number | ERR119 | compile/parse_ref.rs |
| `(?(VERSION>=10.4)`: the minor version | one or two digits, one digit counting as tens (`10.4` is 10.40), then `)`; ERR79 otherwise | a number | compile/parse_cond.rs |
| `(?P` and a character other than `<`, `=`, `>`, `'` | ERR41 at that character | ERR41 after it | compile/parse_ref.rs |

## Matching

| Item | 10.44 | 10.50 | File |
|---|---|---|---|
| `\p{Lu}`, `\p{Ll}`, `\p{Lt}` (and `\P`) with PCRE2_CASELESS, in a class or not | that property only | any cased letter (`\p{L&}`) | compile/generate.rs, compile/parse_ucp.rs |
| A first code unit that an assertion at the start requires, when it is also the required code unit, as in `/(?=a)x?a/` | used, so both count in the least length and `"a"` does not match (10.42 does the same) | not used, `"a"` matches | compile.rs |

## Look-back at an offset

In UTF mode the matchers looked back no further than `check_subject`,
where the check of the UTF starts (the offset less the longest
lookbehind), in two places where the original looks back to the start of
the subject:

- the newline before a place, `WAS_NEWLINE` (`Newline::before()` in
  `src/newline.rs`, `was_newline()` in `src/match/engine.rs`), for `^` of
  multiline and the search for the start of a line when the newline
  convention is ANY or ANYCRLF;
- the Regional Indicators that `extuni()` (`src/extuni.rs`) counts before
  one, for `\X`.

So `(*ANYCRLF)(?m)^c` did not match `"ab\rc"` at offset 3, and `\X` at
offset 4 of four flags took two of them, in the matcher of frames and in
the DFA matcher. Both now read back to the start, which is safe on any
bytes. The tests `utf_matches_at_an_offset_look_back_to_the_subject_start`
in `src/match.rs` and `src/dfa_match/tests.rs` expect the original's
results. The lookbehinds and the word boundaries still stop at
`check_subject`, as in the original.

## Version

`PCRE2_MINOR` is 44 and `PCRE2_DATE` is `2024-06-07` (raw.rs), so that
`PCRE_VERSION`, `PCRE_VERSION_MINOR` and `(?(VERSION>=10.45)...)` agree with
the parser. `UNICODE_VERSION` is 15.0.0, which is what the tables hold.

## Unicode tables

`src/ucd/data.rs`, `ucp.rs` and `ucptables.rs` are converted from php-src's
`ext/pcre/pcre2lib/pcre2_ucd.c`, `pcre2_ucp.h` and `pcre2_ucptables.c`:
PCRE2 10.44 with Unicode 15.0.0, where the published crate has Unicode
17.0.0. So the properties of every character, the script and Boolean
property numbers, the script extensions and the property names are 10.44's,
and the names Unicode 15.1, 16 and 17 added are unknown (ERR47). Two items
of 10.50 that 10.44 lacks are made from these tables: `UCD_NOCASE_RANGES`,
the runs of at least 8 characters with no other case (the rule reproduces
the published 17.0.0 list exactly), and the two Turkish case sets that no
record refers to, added at the end of `UCD_CASELESS_SETS` as 10.50 has them.
`maint/tables_from_pcre2lib.py` made the three files (`--write`); run again,
it gives the same text.

## Speed of a call

PHP makes one call of the matcher for each match, so what a call does
before and after its match is paid by each one. These changes give the
same results, in less code:

- `valid_utf()` (`src/utf.rs`) passes a string of ASCII shorter than 64
  bytes without the check of the standard library, whose setup is most of
  its cost for such a string.
- `MatchData::mark()` (`src/match_data.rs`) gives nothing for a match
  without a mark before it cuts out the parts of the pattern.
- The start of a multiline match without a first code unit moves to the
  next line by a search for the newline when it is one code unit and the
  subject is not UTF (`StartUnits::skip()` in `src/match.rs`), where the
  original tests each place in turn. WordPress's `get_file_data()` reads
  headers this way.
- A search counts for `CALL_TEXT` (64) code units toward native code
  besides the text that it looks at (`src/match/native.rs`,
  `match_with()` in `src/match.rs`), so a pattern searched often on short
  subjects gets its code too.
- A compiled pattern keeps what each match works out from its header and
  code before it looks at the subject (`Plan` in `src/match.rs`: the
  newline, the first opcode, the first and required code units, the start
  bitmap and the start of a line) in a `OnceLock` of `Code`
  (`src/compile.rs`), made by its first match. `Code::header_mut()` drops
  it, so a header changed after compiling gets a new one.
- `match_direct_in()` (`src/match.rs`, in `raw`) runs the direct way of
  native code alone, when the block's buffer of frames is large enough
  for it and keeps no copy of a subject, and gives `None` for any other
  match. Such a match takes nothing from the memory functions, so
  php-pcre runs it outside the scope that keeps PCRE2's blocks out of
  `memory_get_usage()`, and the other matches through `match_in()` inside
  it. `the_direct_way_alone_answers_as_the_whole_match` in
  pcre2-oxide-jit tests it.
- `lean::rest()` (`src/match/direct/lean.rs`) takes its `Search` by
  reference instead of a copy.
- `DirectSearch` (`src/match.rs`, in `raw`) is `match_direct_in()` for the
  matches of one search of PHP: what is the same for all of them (the
  parts of the pattern, the checks of the settings, the limits) is worked
  out once when the search begins,
  `Prepared` in `src/match/direct.rs`, and each match takes only the
  checks of its offset and options. `Search` reads the prepared parts
  through a reference. `direct::run()` takes whether the subject is part
  of a stream in place of the whole state of a global search, so that
  `match_direct_in()` makes none, and `top_of()` in `lean.rs` is a loop
  of its own, which a pattern without captures passes at once.
- The plan of the direct way (`Direct` in `src/match/direct.rs`) has a copy
  of what a match read from the header of the pattern (its limits, its
  options, its longest lookbehind), with the fields that each match reads
  next to each other, so that a search looks at fewer lines of the cache.
  `Prepared` takes only the header and the tables (`Compiled::parts()` in
  `src/compile.rs`), not the parts of the block that `real_code()` cuts
  out, and checks that the native code fits the pattern in debug builds
  alone: `Code::header_mut()` drops the code.

## Native code

- The program of native code (`src/match/program.rs`) takes `^` and `$`
  of multiline (`OP_CIRCM`, `OP_DOLLM`), which the original leaves to the
  engine of the frames, except `^` with `PCRE2_ALT_CIRCUMFLEX`, which PHP
  never sets. The test `other_opcodes_and_options_leave_no_program`
  expects a program for them.
- The program also takes the assertions (`OP_ASSERT`, `OP_ASSERT_NOT`,
  `OP_ASSERTBACK`, `OP_ASSERTBACK_NOT`), the
  fixed moves back at the start of the branches of a lookbehind
  (`OP_REVERSE`) and `OP_FAIL`, as `Inst::Assert`, `Inst::AssertKet`,
  `Inst::Reverse` and `Inst::Fail`; the original leaves them to the engine
  of the frames. A lookbehind whose branch has a length that varies
  (`OP_VREVERSE`) and the non-atomic assertions stay there. WordPress's
  `wp_normalize_path()` replaces `|(?<=.)/+|`. In
  `other_opcodes_and_options_leave_no_program`, assertions that keep no
  program take the place of `(?=a)`, and
  `assertions_decode_with_their_branches_and_moves_back` is new.
- The program also takes atomic groups (`OP_ONCE`), groups with a
  possessive repeat without an upper limit (`OP_BRAPOS`, `OP_CBRAPOS`,
  `OP_SBRAPOS`, `OP_SCBRAPOS`, with `OP_BRAPOSZERO`) and conditional groups
  (`OP_COND`) whose condition is a capture that is set (`OP_CREF`) or an
  assertion, as `Inst::Once`, `Inst::Possessive`, `Inst::CutKet`,
  `Inst::Cond`, `Inst::Cref` and `Inst::CondKet`; the original leaves them
  to the engine of the frames. The other conditions stay there, a capture
  inside an assertion that is a condition (the interpreter keeps it after
  a negative one that matched as well), and an atomic or a conditional
  group that repeats without a limit and not possessively. A pattern of UTF
  mode with one of these groups has no program, as native code has none for
  it. `(?>a)` left
  `other_opcodes_and_options_leave_no_program` for patterns of these, and
  `groups_without_a_way_back_decode_with_their_branches` is new.
- The program also takes a back reference without a repeat (`OP_REF`,
  `OP_REFI`) as `Inst::Ref`, except a caseless one with the cases of
  Unicode, one by a name that several groups have (`OP_DNREF`), and any
  with `PCRE2_MATCH_UNSET_BACKREF`, which PHP never sets. `(a)\1+` takes the
  place of `(a)\1` in `other_opcodes_and_options_leave_no_program`.
- The program also takes the call of a group (`OP_RECURSE`) as
  `Inst::Leave`, where native code leaves the match to the engine of the
  frames, so that a pattern with a call that few tries come to has native
  code. `(a(?1)?b)` left `other_opcodes_and_options_leave_no_program`.
- The program takes patterns of UTF mode (`PCRE2_UTF`) and of
  `PCRE2_UCP`, which the original leaves to the engine of the frames
  (`Program::utf()`). A class (`OP_CLASS`, `OP_NCLASS`, `OP_XCLASS`), a
  property (`OP_PROP`, `OP_NOTPROP`, also as the item of a repeat) and the
  word test of UCP become an `Item::Class` with a map of the code points
  below 256, made with the interpreter's own functions, and a `Wide` for
  those above: `No`, `All`, or `Test(k)`, a `WideTest` that native code
  asks through a call (`WideTest::matches_at()`, which reads the character
  with the interpreter's `get_char_inc()`). A character of several bytes
  becomes one `Item::Char` for each byte, and the word boundaries of UTF
  mode and of UCP become `Inst::Boundary`. A caseless character and one
  of `OP_NOT` or `OP_NOTI` from 128 on in UTF mode, and the repeats of the
  last two, become an `Item::Class` of the character and its other case
  or of every other character (`char_class()`, with `WideTest::Chars`
  where a case is above 255), as the original reads such a character
  whole. A repeat of a character from 128 on, caseless or not, becomes an
  `Item::Chars` (`repeated_char()`, `Program::chars()`), whose test in
  native code compares the code units of the character and then those of
  its other case, as the original does. A caseless character from 128 on
  in UCP mode without UTF, and `\C` in UTF mode, still leave no program. `Fit`
  compares the options `PCRE2_UTF`, `PCRE2_UCP` and
  `PCRE2_MATCH_INVALID_UTF`, so a pattern with the last keeps no program.
  `native_runs()` (`src/match/leads.rs`) reads the leads with the UTF
  flag, so that its maps hold only the units below 128 that start a
  character, and `prop_min_resume_point()` (`src/match/repeat_prop.rs`)
  is `pub(super)`, for the program. In
  `other_opcodes_and_options_leave_no_program`, `a` keeps a program in
  UTF and UCP mode and the refused items keep none, and
  `utf_mode_decodes_characters_classes_and_properties` and
  `utf_mode_decodes_cases_negations_and_repeats_above_127` are new.
- The direct way of a match with native code (`src/match/direct.rs`)
  refused patterns of UTF mode; it takes them now. Their starts move on
  by characters (`Starts::next()`), their start units and the search for
  the start of a line read UTF, and their prefix holds only characters
  below 128. A match that checks its subject checks it from the longest
  lookbehind before the offset, as `run_match()` does (`utf_ready()`,
  which keeps no answer, as PHP checks only the first match of a call),
  and leaves an offset inside a character and a subject that is not valid
  UTF to the full way, which gives their errors. The loop of the starts
  moves on by a `Step` (`Units`, `Chars`, `Runs`), so that the loop of a
  pattern that is neither in UTF mode nor skips runs is as it was. A pattern whose search skips the run of a property
  after a failed try (`skips_runs`) was refused too; the direct way tries
  its starts one at a time and skips such runs as `run_match()` does
  (`Advance::direct()`, `next_start_in()` in `src/match/leads.rs`).
  `the_direct_way_alone_answers_as_the_whole_match` in pcre2-oxide-jit has
  seven patterns of UTF mode and one that skips runs.
- `DirectSearch::run()` has a short way for the most common match, one of
  code without a stack that takes all its starts in one call, or has one
  start (an anchored pattern, or the search after an empty match), and no
  option but those of the start (`Prepared::run_plain()` in
  `src/match/direct.rs`, `plain()` in `src/match/direct/lean.rs`). It writes
  the same results without the loop of the starts. The other matches run in
  `DirectSearch::run_other()`. Native code runs such a match by a call of its
  own (`Native::run_plain()`, `Native::plain()` and `PlainCode` in
  `src/match/native.rs`), whose `Call` is written once, with the bits of the
  options that the plan has from the code. A pattern without captures makes
  no room for them. Test: `the_starts_of_a_plain_call_are_in_the_subject`,
  and `plain_searches_answer_as_the_interpreter` in pcre2-oxide-jit.
- `make_native_within()` (`src/compile.rs`) names a function that runs what
  makes a pattern's native code: that happens in a search, but the code lasts
  as long as the pattern, and php-pcre allocates the two in different places.

## Tests

The crate's own unit tests expect 10.44's codes and offsets wherever the
patches change them; each changed value was taken from the C library as
above, and those that depend on the Unicode data expect what the C library
of 10.44 gives with its tables. The 25 tests that exercise syntax 10.44
refuses (`(*scs:`, Perl's extended classes, lists of groups after a call,
`(*TURKISH_CASING)`), and the one that replays classes 10.50 compiled with
the numbers of its Unicode 17.0.0 tables (`xclass.rs`), are marked
`#[ignore]` with a reason that starts with `php-pcre:`. All the others pass.

## What is still 10.50's

- The error texts of 10.50 that 10.44 words differently are replaced in
  php-pcre (`src/error_texts.rs`), not here.
- The matcher has no JIT, as published. Its limits (`pcre.backtrack_limit`,
  `pcre.recursion_limit`) count as 10.44's interpreter does. php-pcre gives
  hot 8-bit, non-UTF patterns native code with pcre2-oxide-jit, vendored
  beside this crate (`../pcre2-oxide-jit`), which counts them the same way.
