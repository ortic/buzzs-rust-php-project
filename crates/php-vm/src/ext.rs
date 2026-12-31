// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! The extension API: how native modules (`ext/*` bindings) register
//! functions, constants, INI entries and classes with the VM.
//!
//! An extension is a type implementing [`Extension`]. The CLI passes the
//! list of extensions to [`Vm::with_extensions`]; each one receives a
//! [`ModuleBuilder`] during VM startup (`MINIT`) and registers its symbols.
//!
//! Native functions are declared with a PHP stub signature, e.g.
//! `"ctype_digit(mixed $text): bool"`. The VM parses it once and then
//! performs PHP's argument handling for every call: arity errors
//! (`ArgumentCountError`), named arguments, by-reference parameters,
//! scalar coercion following the caller's `strict_types`, the
//! "Passing null to parameter #N" deprecation and the
//! "`func()`: Argument #N ($x) must be of type T, U given" `TypeError`. The
//! handler then receives already-coerced values in [`Args`].
//!
//! See `crates/php-vm/EXTENSIONS.md` for a walkthrough.

use crate::class::Class;
use crate::func::{flags, Builtin, Func, Method};
use crate::vm::Vm;
use php_runtime::Kind;
use php_runtime::{
    ArrayKey, BinaryOp, CastTarget, Obj, PhpRef, PropertyPurpose, Value, ZArray, ZStr,
};
use php_support::ini::IniDirective;
use std::rc::Rc;

pub use crate::builtins::classbuilder::{native_method, ClassBuilder};
pub use crate::builtins::sig::{parse_sig_borrowed as parse_signature, parse_sig_borrowed, Sig};
pub use crate::compiler::attrs::ExtAttributeValidator;
pub use crate::fiber::{register_zend_test_fiber, FiberState};
pub use crate::func::{Args, BeforeArgsFn, BuiltinFn as NativeFn};
pub use crate::observer::{FiberContext, ObservedFrame, ObserverHooks};
pub use crate::vm::{Throw, VmResult};

/// Method/property flag bits for [`ClassBuilder`].
pub mod acc {
    pub use crate::func::flags::{
        ABSTRACT, DEPRECATED, FINAL, NO_MODULE, PRIVATE, PROTECTED, PUBLIC, PURE, READONLY, STATIC,
        STATIC_KEEPS_THIS, VIRTUAL,
    };
}

/// Class flag bits for [`ClassBuilder::flags`].
pub mod class_flags {
    pub use crate::class::cflags::{
        ABSTRACT, ALLOW_DYNAMIC, FINAL, INTERFACE, NATIVE_STATE, NOT_SERIALIZABLE, NO_CLONE,
        NO_DYNAMIC_PROPERTIES, NO_NEW, READONLY,
    };
}

/// An INI `on_modify` handler (`ZEND_INI_MH`): receives the new value
/// before `ini_set()` applies it; `Ok(false)` rejects the change
/// (`ini_set()` returns `false`). After `ini_restore()` it is called with
/// the restored value (the result is ignored).
pub type IniModifyFn = fn(&mut Vm, &[u8]) -> VmResult<bool>;

/// One element of an extension's `phpinfo()` section (`PHP_MINFO`):
/// the `php_info_print_table_*` calls.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InfoItem {
    /// `php_info_print_table_start()`.
    TableStart,
    /// `php_info_print_table_end()`.
    TableEnd,
    /// `php_info_print_table_header(n, ...)`.
    Header(Vec<String>),
    /// `php_info_print_table_colspan_header(n, text)`.
    ColspanHeader(String),
    /// `php_info_print_table_row(n, ...)`.
    Row(Vec<String>),
    /// `DISPLAY_INI_ENTRIES()`.
    IniEntries,
}

/// Why [`ClassHooks::read_dimension`] is being called (the `type`
/// argument of `read_dimension`: `BP_VAR_R`/`IS`/`W`/`RW`/`UNSET`), read
/// with [`Vm::dimension_context`] inside the hook.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DimensionCtx {
    /// `$o[k]` read.
    #[default]
    Read,
    /// `isset($o[k][..])` / `??` (quiet).
    Is,
    /// Intermediate of a nested write (`$o[k][..] = v`, `&$o[k]`).
    Write,
    /// Compound assignment / increment (`$o[k] .= v`, `$o[k][..]++`).
    ReadWrite,
    /// Intermediate of a nested unset (`unset($o[k][..])`).
    Unset,
    /// `$o[][..] = v`: the key passed is null.
    Append,
    /// `$o[][..] .= v` (`BP_VAR_RW` without an offset): the key passed is
    /// null.
    AppendRw,
}

/// Why [`ClassHooks::read_property`] is being called (`BP_VAR_*` of
/// `read_property`/`get_property_ptr_ptr`), read with
/// [`Vm::property_context`] inside the hook.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PropCtx {
    /// `$o->p` read.
    #[default]
    Read,
    /// Quiet read: `isset($o->p->q)`, `$o->p ?? x`.
    Isset,
    /// Intermediate of a nested write (`$o->p->q = v`, `$o->p[] = v`).
    Write,
    /// Intermediate of a nested compound assignment or increment
    /// (`$o->p[k] .= v`, `$o->p[k]++`).
    ReadWrite,
    /// The operand of a compound assignment or increment of the property
    /// itself (`$o->p .= v`, `$o->p++`): an answered reference is the place
    /// `get_property_ptr_ptr` gives, which the result goes to, any other
    /// value what `read_property` gives, `write_property` then taking the
    /// result.
    Compound,
    /// Intermediate of a nested unset (`unset($o->p->q)`).
    Unset,
    /// Reference taken (`&$o->p`, by-ref argument, `foreach (... as &$v)`).
    Ref,
    /// `property_exists()` asking `has_property` (`ZEND_PROPERTY_EXISTS`):
    /// answer whether the property exists at all, even if null.
    Exists,
}

/// Result of an include opener hook.
#[derive(Debug)]
pub enum IncludeOpen {
    /// Opened: the source and the path to record (`__FILE__`, `*_once`).
    Opened {
        /// The file contents.
        source: Vec<u8>,
        /// The opened path (e.g. a `phar://` URL).
        opened_path: ZStr,
    },
    /// Failed; the opener already emitted its warnings. The VM adds
    /// "Failed opening ... for inclusion" / the `require` fatal.
    Failed,
    /// Not for this opener: the VM opens a plain file itself.
    NotHandled,
}

/// A builtin method's result read straight from its object, for a call
/// that passes no argument; `None` where the method would do more (throw,
/// call back, look at another object), and the call then runs its handler.
/// It must not raise, call back into the VM or change the object.
pub type QuickMethodFn = fn(&php_runtime::Obj) -> Option<php_runtime::Value>;

/// The string `o`'s class's native `__toString()` answers when it only
/// reads the object's state ([`QuickMethodFn`]); `None` for any other
/// object.
#[must_use]
pub fn string_in_state(o: &php_runtime::Obj) -> Option<php_runtime::ZStr> {
    let m = crate::object::class_of(o).magic.to_string.as_ref()?;
    match m.quick()?(o)?.into_owned() {
        php_runtime::Owned::Str(s) => Some(s),
        _ => None,
    }
}

/// The [`QuickMethodFn`] of method `method` (as declared) of class `class`
/// (the declaring one), if it has one.
pub type QuickMethodResolverFn = fn(class: &[u8], method: &[u8]) -> Option<QuickMethodFn>;

/// A builtin method the module carries out on the object alone, given
/// the call's arguments as passed (none of them by name): it may change
/// the object's own state, and returns what the call returns. It must
/// not raise, throw or call back into the VM. `None`: it did nothing and
/// the VM makes the call as usual, which is how every case with a
/// diagnostic, an exception, a conversion or user code is left to the
/// method's handler. Unlike a [`QuickMethodFn`] it is only ever asked
/// when the script makes that call.
pub type QuickCallFn = fn(&php_runtime::Obj, &[php_runtime::Value]) -> Option<php_runtime::Value>;

/// The [`QuickCallFn`] of method `method` (as declared) of class `class`
/// (as declared), if the module has one.
pub type QuickCallResolverFn = fn(class: &[u8], method: &[u8]) -> Option<QuickCallFn>;

/// `zend_stream_open_function`: opens `include`/`require` targets
/// (receives the name as written and "`include"/"require_once`"/...).
pub type IncludeOpenerFn = fn(&mut Vm, &[u8], &str) -> VmResult<IncludeOpen>;

/// Transforms script source before compilation (main script and
/// includes), e.g. phar stubs (`zend_compile_file` override).
pub type SourceFilterFn = fn(&mut Vm, &ZStr, Vec<u8>) -> VmResult<Vec<u8>>;

/// Whether the installed [`SourceFilterFn`] may rewrite the source of the
/// script at a path. A script cache serves a script without reading it
/// only when the filter would leave it alone; without a probe it is
/// assumed to rewrite anything.
pub type SourceFilterProbeFn = fn(&ZStr) -> bool;

/// Owned script list and current mbstring internal/substitution settings.
#[derive(Clone, Debug)]
pub struct ScriptEncodingSettings {
    /// Parsed `zend.script_encoding`, including language-specific `auto`.
    pub script_encodings: Vec<&'static php_mbstring::Encoding>,
    /// Effective mbstring request settings. The VM supplies Unicode detection
    /// and PHP numeric precision from INI.
    pub options: php_parser::ScriptEncodingOptions<'static>,
}

/// Supplies configured scanner encoding and current mbstring substitution state.
pub type ScriptEncodingFn = fn(&Vm) -> ScriptEncodingSettings;

/// A named native output handler (`php_output_handler_alias_ctor_t`):
/// receives the buffer and the `PHP_OUTPUT_HANDLER_*` mode; `Ok(None)`
/// means failure (the buffer passes through).
pub type OutputHandlerFn = fn(&mut Vm, &[u8], i32) -> VmResult<Option<Vec<u8>>>;

/// Initializes a native handler before the stack's lock/conflict checks.
pub type OutputHandlerInitFn = fn(&mut Vm, usize, i32) -> VmResult<()>;

/// A native output alias and its optional constructor.
#[derive(Debug, Clone, Copy)]
pub struct OutputHandlerAlias {
    /// The native callback.
    pub handler: OutputHandlerFn,
    /// The constructor, if this handler has per-handler state.
    pub init: Option<OutputHandlerInitFn>,
}

/// Checks a module's handler conflicts before pushing a buffer.
pub type OutputHandlerConflictFn = fn(&mut Vm, &[u8]) -> bool;

/// Refreshes request settings before an internal handler runs.
pub type OutputHandlerHookFn = fn(&mut Vm);

/// Performs a SAPI header add/replace operation, returning its actual result.
pub type ResponseHeaderFn = fn(&mut Vm, &[u8], bool, i64) -> VmResult<bool>;

/// A SAPI's `sapi_send_headers()` with the VM at hand (`php_header()`):
/// runs the `header_register_callback()` callable and sends the headers;
/// returns whether output may follow (`false` for a HEAD request).
pub type SendHeadersFn = fn(&mut Vm) -> bool;

/// A SAPI's `sapi_flush()`, run by the output layer after each write
/// under `implicit_flush`.
pub type SapiFlushFn = fn(&mut Vm);

/// A SAPI's execution timer: (re)armed with `max_execution_time` seconds
/// (0 = none) in place of the VM's CPU-time timer (`zend_set_timeout`).
pub type TimerFn = fn(&mut Vm, i64);

/// An event of the SAPI's `multipart/form-data` parser
/// (`MULTIPART_EVENT_*` in `main/rfc1867.h`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rfc1867Event<'a> {
    /// `MULTIPART_EVENT_START`: parsing begins.
    Start {
        /// The request's `Content-Length`.
        content_length: i64,
    },
    /// `MULTIPART_EVENT_FORMDATA`: a regular form field.
    FormData {
        /// The field name.
        name: &'a [u8],
        /// The field value.
        value: &'a [u8],
    },
    /// `MULTIPART_EVENT_FILE_START`: a file upload begins.
    FileStart {
        /// The field name.
        name: &'a [u8],
        /// The client's file name.
        filename: &'a [u8],
    },
    /// `MULTIPART_EVENT_FILE_DATA`: a chunk of the file was read.
    FileData {
        /// Bytes of the file written before this chunk.
        offset: i64,
        /// Length of the chunk.
        length: i64,
    },
    /// `MULTIPART_EVENT_FILE_END`: the upload finished.
    FileEnd {
        /// The temporary file, if one was created.
        temp_filename: Option<&'a [u8]>,
        /// The `UPLOAD_ERR_*` code (0 on success).
        cancel_upload: i64,
    },
    /// `MULTIPART_EVENT_END`: parsing finished.
    End,
}

/// `php_rfc1867_callback`: observes the multipart parser's events, given
/// the body bytes read so far (`SG(read_post_bytes)`). Returning `false`
/// is `FAILURE` (the field is skipped, or the upload cancelled).
pub type Rfc1867Fn = fn(&mut Vm, Rfc1867Event<'_>, i64) -> bool;

/// The `$options` of one `request_parse_body()` call
/// (`SG(request_parse_body_context).options_cache`): each given limit
/// replaces its INI setting for that parse only
/// (`REQUEST_PARSE_BODY_OPTION_GET()` in `main/SAPI.h`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ParseBodyOptions {
    /// `max_file_uploads`.
    pub max_file_uploads: Option<i64>,
    /// `max_input_vars`.
    pub max_input_vars: Option<i64>,
    /// `max_multipart_body_parts`.
    pub max_multipart_body_parts: Option<i64>,
    /// `post_max_size`, in bytes.
    pub post_max_size: Option<i64>,
    /// `upload_max_filesize`, in bytes.
    pub upload_max_filesize: Option<i64>,
}

/// A web SAPI's part of `request_parse_body()` (`ext/standard/http.c`),
/// run once the options are validated: `sapi_read_post_data()` reads the
/// request body again and `sapi_handle_post()` runs the POST handler of
/// its content type into fresh arrays, returned as `($post, $files)`
/// (`$_POST` and `$_FILES` stay as they are), for any request method.
/// The handler's problems that are warnings during request startup throw
/// `RequestParseBodyException` instead
/// (`SG(request_parse_body_context).throw_exceptions`), as do a missing
/// content type ("Request does not provide a content type") and one
/// without a handler (`Content-Type "%s" is not supported`). Uploaded
/// files join [`Vm::rfc1867_uploaded_files`].
pub type ParseBodyFn = fn(&mut Vm, &ParseBodyOptions) -> VmResult<(ZArray, ZArray)>;

/// A `PHP_MINFO` callback.
pub type ModuleInfoFn = fn(&mut Vm) -> Vec<InfoItem>;

/// Which request input a [`RequestInputFn`] parses (`PARSE_GET`,
/// `PARSE_POST`, `PARSE_COOKIE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestInput {
    /// The query string (`$_GET`).
    Get,
    /// An `application/x-www-form-urlencoded` body (`$_POST`).
    Post,
    /// The `Cookie` header (`$_COOKIE`).
    Cookie,
}

/// `sapi_register_treat_data()` / the urlencoded POST entry of an
/// extension (mbstring's `mbstr_treat_data` with
/// `mbstring.encoding_translation`): parses `data` into `track`, or returns
/// `None` to leave the input to the default parser.
pub type RequestInputFn =
    fn(&mut Vm, RequestInput, &[u8], &mut php_runtime::ZArray) -> Option<VmResult<()>>;

thread_local! {
    /// [`ModuleBuilder::on_module_shutdown`].
    static MODULE_SHUTDOWN_HOOKS: std::cell::RefCell<Vec<fn()>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// `zend_shutdown()`, once this thread has served its last request: runs
/// what the extensions registered to give up what outlives requests
/// (`EG(persistent_list)`). A thread's end is too late for it, because
/// thread-locals are destroyed in an order of their own.
pub fn module_shutdown() {
    for hook in MODULE_SHUTDOWN_HOOKS.take().into_iter().rev() {
        hook();
    }
}

thread_local! {
    static REQUEST_INPUT_HOOK: std::cell::Cell<Option<RequestInputFn>> =
        const { std::cell::Cell::new(None) };
}

/// Whether a `preg_*` call with the pattern `pattern` can report nothing
/// (the pattern is compiled and cached for the current settings, so no
/// compilation warning can follow), installed by the PCRE extension: the
/// tape then calls `preg_match($pattern, $subject)` and
/// `preg_replace($pattern, $replacement, $subject)` of strings without a
/// frame (`special::leaf::PREG_MATCH`; `preg_replace` and `preg_split`
/// are direct functions answered by [`PregReplaceInPlaceFn`] and
/// [`PregSplitInPlaceFn`]).
pub type PregLeafFn = fn(&ZStr) -> bool;

static PREG_LEAF_HOOK: std::sync::OnceLock<PregLeafFn> = std::sync::OnceLock::new();

/// Installs the PCRE extension's [`PregLeafFn`].
pub fn set_preg_leaf_hook(f: PregLeafFn) {
    let _ = PREG_LEAF_HOOK.set(f);
}

/// `json_encode($value[, $flags[, $depth]])` of a plain value (scalars,
/// strings and arrays of these) under flags that cannot make it fail,
/// installed by the JSON extension: given the sent values and
/// `serialize_precision`, the encoded string, or `None` to leave the call
/// to the handler (which reports any error and checks `memory_limit`).
/// The direct function `json_encode` calls it.
pub type JsonEncodeLeafFn = fn(&[&Value], i64) -> Option<Value>;

thread_local! {
    static JSON_ENCODE_HOOK: std::cell::Cell<Option<JsonEncodeLeafFn>> =
        const { std::cell::Cell::new(None) };
}

/// Installs the JSON extension's [`JsonEncodeLeafFn`].
pub fn set_json_encode_hook(f: JsonEncodeLeafFn) {
    JSON_ENCODE_HOOK.with(|h| h.set(Some(f)));
}

/// The installed [`JsonEncodeLeafFn`]'s answer; `None` without one.
#[inline]
pub(crate) fn json_encode_leaf(args: &[&Value], precision: i64) -> Option<Value> {
    JSON_ENCODE_HOOK
        .try_with(std::cell::Cell::get)
        .ok()
        .flatten()
        .and_then(|f| f(args, precision))
}

/// `json_decode($json[, $associative[, $depth[, $flags]]])`, run directly from
/// `DO_ICALL` without `Args` framing when no exception/OOM occurs.
pub type JsonDecodeLeafFn = fn(&mut Vm, &[&Value]) -> Option<Value>;

thread_local! {
    static JSON_DECODE_HOOK: std::cell::Cell<Option<JsonDecodeLeafFn>> =
        const { std::cell::Cell::new(None) };
}

/// Installs the JSON extension's [`JsonDecodeLeafFn`].
pub fn set_json_decode_hook(f: JsonDecodeLeafFn) {
    JSON_DECODE_HOOK.with(|h| h.set(Some(f)));
}

/// The installed [`JsonDecodeLeafFn`]'s answer; `None` without one.
#[inline]
pub(crate) fn json_decode_leaf(vm: &mut Vm, args: &[&Value]) -> Option<Value> {
    JSON_DECODE_HOOK
        .try_with(std::cell::Cell::get)
        .ok()
        .flatten()
        .and_then(|f| f(vm, args))
}

/// `http_build_query($data[, $numeric_prefix[, $arg_separator[,
/// $encoding_type]]])` of plain data (scalars and arrays of them), installed
/// by the `standard` extension: given the sent values, the encoded string,
/// or `None` to leave the call to the handler (objects, references, large
/// output, any argument error). The direct function `http_build_query`
/// calls it.
pub type HttpBuildQueryLeafFn = fn(&Vm, &[&Value]) -> Option<Value>;

thread_local! {
    static HTTP_BUILD_QUERY_HOOK: std::cell::Cell<Option<HttpBuildQueryLeafFn>> =
        const { std::cell::Cell::new(None) };
}

/// Installs the `standard` extension's [`HttpBuildQueryLeafFn`].
pub fn set_http_build_query_hook(f: HttpBuildQueryLeafFn) {
    HTTP_BUILD_QUERY_HOOK.with(|h| h.set(Some(f)));
}

/// The installed [`HttpBuildQueryLeafFn`]'s answer; `None` without one.
#[inline]
pub(crate) fn http_build_query_leaf(vm: &Vm, args: &[&Value]) -> Option<Value> {
    HTTP_BUILD_QUERY_HOOK
        .try_with(std::cell::Cell::get)
        .ok()
        .flatten()
        .and_then(|f| f(vm, args))
}

/// `preg_match($pattern, $subject, $matches)` (or `preg_match_all`, when
/// the flag is set) of the variable `$matches`, run in place, installed by
/// the PCRE extension: with the variable's slot, it matches and stores the
/// new `$matches` straight into it, and answers the call's result. `None`
/// leaves the slot as it was and declines: the extension answers only when
/// the pattern is compiled and cached for the current settings, no
/// warning, error or `memory_limit` overrun can follow, and what the
/// variable holds can be dropped without running any PHP code. The call
/// then runs as the framed one.
pub type PregMatchInPlaceFn = fn(&ZStr, &ZStr, bool, i64, i64, &mut Value) -> Option<Value>;

/// `preg_match($pattern, $subject)` without `$matches` (`ZEND_FRAMELESS_ICALL_2`),
/// run in place for a cached compiled pattern without `Args` or a call frame.
pub type PregMatch2InPlaceFn = fn(&ZStr, &ZStr) -> Option<Value>;

/// `preg_match_all($pattern, $subject)` without `$matches` (2 args): returns
/// the match count without building any `$matches` array.
pub type PregMatchAll2InPlaceFn = fn(&ZStr, &ZStr) -> Option<Value>;

/// `preg_replace($pattern, $replacement, $subject, $limit, &$count)` of three
/// strings with by-ref `$count`.
pub type PregReplaceCountInPlaceFn = fn(&ZStr, &ZStr, &ZStr, i64, &mut Value) -> Option<Value>;

static PREG_MATCH_HOOK: std::sync::OnceLock<PregMatchInPlaceFn> = std::sync::OnceLock::new();
static PREG_MATCH2_HOOK: std::sync::OnceLock<PregMatch2InPlaceFn> = std::sync::OnceLock::new();
static PREG_MATCH_ALL2_HOOK: std::sync::OnceLock<PregMatchAll2InPlaceFn> =
    std::sync::OnceLock::new();
static PREG_REPLACE_COUNT_HOOK: std::sync::OnceLock<PregReplaceCountInPlaceFn> =
    std::sync::OnceLock::new();

/// Installs the PCRE extension's [`PregMatchInPlaceFn`].
pub fn set_preg_match_hook(f: PregMatchInPlaceFn) {
    let _ = PREG_MATCH_HOOK.set(f);
}

/// Installs the PCRE extension's [`PregMatch2InPlaceFn`].
pub fn set_preg_match2_hook(f: PregMatch2InPlaceFn) {
    let _ = PREG_MATCH2_HOOK.set(f);
}

/// Installs the PCRE extension's [`PregMatchAll2InPlaceFn`].
pub fn set_preg_match_all2_hook(f: PregMatchAll2InPlaceFn) {
    let _ = PREG_MATCH_ALL2_HOOK.set(f);
}

/// Installs the PCRE extension's [`PregReplaceCountInPlaceFn`].
pub fn set_preg_replace_count_hook(f: PregReplaceCountInPlaceFn) {
    let _ = PREG_REPLACE_COUNT_HOOK.set(f);
}

/// The installed [`PregMatchInPlaceFn`]'s answer; `None` without one.
#[inline]
pub(crate) fn preg_match_in_place(
    pattern: &ZStr,
    subject: &ZStr,
    global: bool,
    flags: i64,
    offset: i64,
    slot: &mut Value,
) -> Option<Value> {
    let f = *PREG_MATCH_HOOK.get()?;
    f(pattern, subject, global, flags, offset, slot)
}

/// The installed [`PregMatch2InPlaceFn`]'s answer; `None` without one.
#[inline]
pub(crate) fn preg_match2_in_place(pattern: &ZStr, subject: &ZStr) -> Option<Value> {
    let f = *PREG_MATCH2_HOOK.get()?;
    f(pattern, subject)
}

/// The installed [`PregMatchAll2InPlaceFn`]'s answer; `None` without one.
#[inline]
pub(crate) fn preg_match_all2_in_place(pattern: &ZStr, subject: &ZStr) -> Option<Value> {
    let f = *PREG_MATCH_ALL2_HOOK.get()?;
    f(pattern, subject)
}

/// The installed [`PregReplaceCountInPlaceFn`]'s answer; `None` without one.
#[inline]
pub(crate) fn preg_replace_count_in_place(
    pattern: &ZStr,
    replacement: &ZStr,
    subject: &ZStr,
    limit: i64,
    count_slot: &mut Value,
) -> Option<Value> {
    let f = *PREG_REPLACE_COUNT_HOOK.get()?;
    f(pattern, replacement, subject, limit, count_slot)
}

/// `preg_replace($pattern, $replacement, $subject, $limit)` of three
/// strings, run without a call frame, installed by the PCRE extension:
/// the new string, or `None` (declined, no side effect) unless the
/// pattern is compiled and cached for the current settings and no
/// warning, error or `memory_limit` overrun can follow.
pub type PregReplaceInPlaceFn = fn(&ZStr, &ZStr, &ZStr, i64) -> Option<Value>;

/// `preg_split($pattern, $subject, $limit, $flags)`, run without a call
/// frame (see [`PregReplaceInPlaceFn`]).
pub type PregSplitInPlaceFn = fn(&ZStr, &ZStr, i64, i64) -> Option<Value>;

/// What `preg_replace_callback($pattern, $callback, $subject)` asks before
/// anything is set up for the callback, installed by the PCRE extension:
/// whether the subject has no match of the pattern, which makes the
/// subject itself the call's answer. `true` only for a pattern compiled
/// and cached for the current settings for which PCRE2 reports no match
/// and no error; `preg_last_error()` is `PREG_NO_ERROR` then, as after the
/// call. `false` (nothing done) leaves all of it to the framed call.
pub type PregNoMatchFn = fn(&ZStr, &ZStr) -> bool;

static PREG_NO_MATCH_HOOK: std::sync::OnceLock<PregNoMatchFn> = std::sync::OnceLock::new();
static PREG_REPLACE_HOOK: std::sync::OnceLock<PregReplaceInPlaceFn> = std::sync::OnceLock::new();
static PREG_SPLIT_HOOK: std::sync::OnceLock<PregSplitInPlaceFn> = std::sync::OnceLock::new();

/// Installs the PCRE extension's [`PregNoMatchFn`].
pub fn set_preg_no_match_hook(f: PregNoMatchFn) {
    let _ = PREG_NO_MATCH_HOOK.set(f);
}

/// The installed [`PregNoMatchFn`]'s answer; `false` without one.
#[inline]
pub(crate) fn preg_no_match(pattern: &ZStr, subject: &ZStr) -> bool {
    PREG_NO_MATCH_HOOK
        .get()
        .is_some_and(|f| f(pattern, subject))
}

/// Installs the PCRE extension's [`PregReplaceInPlaceFn`].
pub fn set_preg_replace_hook(f: PregReplaceInPlaceFn) {
    let _ = PREG_REPLACE_HOOK.set(f);
}

/// Installs the PCRE extension's [`PregSplitInPlaceFn`].
pub fn set_preg_split_hook(f: PregSplitInPlaceFn) {
    let _ = PREG_SPLIT_HOOK.set(f);
}

/// `preg_grep($pattern, $array, $flags)` of an array of strings, run
/// without a call frame (see [`PregReplaceInPlaceFn`]): declines too when
/// an entry is not a string (its conversion could warn or throw).
pub type PregGrepInPlaceFn = fn(&ZStr, &php_runtime::ZArray, i64) -> Option<Value>;

static PREG_GREP_HOOK: std::sync::OnceLock<PregGrepInPlaceFn> = std::sync::OnceLock::new();

/// Installs the PCRE extension's [`PregGrepInPlaceFn`].
pub fn set_preg_grep_hook(f: PregGrepInPlaceFn) {
    let _ = PREG_GREP_HOOK.set(f);
}

/// The installed [`PregGrepInPlaceFn`]'s answer; `None` without one.
#[inline]
pub(crate) fn preg_grep_in_place(
    pattern: &ZStr,
    input: &php_runtime::ZArray,
    flags: i64,
) -> Option<Value> {
    let f = *PREG_GREP_HOOK.get()?;
    f(pattern, input, flags)
}

/// The installed [`PregReplaceInPlaceFn`]'s answer; `None` without one.
#[inline]
pub(crate) fn preg_replace_in_place(
    pattern: &ZStr,
    replacement: &ZStr,
    subject: &ZStr,
    limit: i64,
) -> Option<Value> {
    let f = *PREG_REPLACE_HOOK.get()?;
    f(pattern, replacement, subject, limit)
}

/// The installed [`PregSplitInPlaceFn`]'s answer; `None` without one.
#[inline]
pub(crate) fn preg_split_in_place(
    pattern: &ZStr,
    subject: &ZStr,
    limit: i64,
    flags: i64,
) -> Option<Value> {
    let f = *PREG_SPLIT_HOOK.get()?;
    f(pattern, subject, limit, flags)
}

/// The procedural date functions [`DateInPlaceFn`] runs (its first
/// argument).
pub mod date_fn {
    /// `date_format(DateTimeInterface, string)`.
    pub const FORMAT: u8 = 0;
    /// `date_timestamp_get(DateTimeInterface)`.
    pub const TIMESTAMP_GET: u8 = 1;
    /// `date_offset_get(DateTimeInterface)`.
    pub const OFFSET_GET: u8 = 2;
    /// `date_modify(DateTime, string)`.
    pub const MODIFY: u8 = 3;
    /// `date_add(DateTime, DateInterval)`.
    pub const ADD: u8 = 4;
    /// `date_sub(DateTime, DateInterval)`.
    pub const SUB: u8 = 5;
    /// `date_timezone_set(DateTime, DateTimeZone)`.
    pub const TIMEZONE_SET: u8 = 6;
    /// `date_time_set(DateTime, int, int[, int[, int]])`.
    pub const TIME_SET: u8 = 7;
    /// `date_date_set(DateTime, int, int, int)`.
    pub const DATE_SET: u8 = 8;
    /// `date_isodate_set(DateTime, int, int[, int])`.
    pub const ISODATE_SET: u8 = 9;
    /// `date_timestamp_set(DateTime, int)`.
    pub const TIMESTAMP_SET: u8 = 10;
    /// `date_timezone_get(DateTimeInterface)`.
    pub const TIMEZONE_GET: u8 = 11;
    /// `timezone_name_get(DateTimeZone)`.
    pub const TIMEZONE_NAME_GET: u8 = 12;
    /// `date_get_last_errors()`.
    pub const GET_LAST_ERRORS: u8 = 13;
    /// `date_diff(DateTimeInterface, DateTimeInterface[, bool])`.
    pub const DIFF: u8 = 14;
}

/// A procedural date function ([`date_fn`]) on a date object and its
/// sent values, run without a call frame, installed by the date
/// extension (it alone sees the native state of the objects): the
/// function's result, or `None` (declined, nothing changed) unless the
/// values have the exact types its parameters take, the objects are
/// initialised instances of the classes they must be, and the call
/// reports nothing (no warning, no exception). The call then runs as the
/// framed one, which settles the error.
pub type DateInPlaceFn = fn(&Vm, u8, &[&Value]) -> Option<Value>;

thread_local! {
    static DATE_HOOK: std::cell::Cell<Option<DateInPlaceFn>> =
        const { std::cell::Cell::new(None) };
}

/// Installs the date extension's [`DateInPlaceFn`].
pub fn set_date_in_place_hook(f: DateInPlaceFn) {
    DATE_HOOK.with(|h| h.set(Some(f)));
}

/// The installed [`DateInPlaceFn`]'s answer; `None` without one.
#[inline]
pub(crate) fn date_in_place(vm: &Vm, op: u8, args: &[&Value]) -> Option<Value> {
    let f = DATE_HOOK.try_with(std::cell::Cell::get).ok().flatten()?;
    f(vm, op, args)
}

/// The procedural intl functions [`IntlInPlaceFn`] runs (its second argument).
pub mod intl_fn {
    /// `intltz_get_gmt()`.
    pub const TZ_GET_GMT: u8 = 0;
    /// `intltz_get_unknown()`.
    pub const TZ_GET_UNKNOWN: u8 = 1;
    /// `intltz_get_tz_data_version()`.
    pub const TZ_GET_DATA_VERSION: u8 = 2;
    /// `intltz_get_id_for_windows_id()`.
    pub const TZ_GET_ID_FOR_WINDOWS_ID: u8 = 3;
}

/// A procedural intl function ([`intl_fn`]) run without a call frame,
/// installed by the intl extension.
pub type IntlInPlaceFn = fn(&Vm, u8, &[&Value]) -> Option<Value>;

thread_local! {
    static INTL_HOOK: std::cell::Cell<Option<IntlInPlaceFn>> =
        const { std::cell::Cell::new(None) };
    static FILTER_HAS_VAR_HOOK: std::cell::Cell<Option<FilterHasVarFn>> =
        const { std::cell::Cell::new(None) };
    static JSON_LAST_ERROR_MSG_HOOK: std::cell::Cell<Option<JsonLastErrorMsgFn>> =
        const { std::cell::Cell::new(None) };
}

/// Hook installed by the json extension for `json_last_error_msg()`.
pub type JsonLastErrorMsgFn = fn() -> Value;

/// Installs the json extension's [`JsonLastErrorMsgFn`].
pub fn set_json_last_error_msg_hook(f: JsonLastErrorMsgFn) {
    JSON_LAST_ERROR_MSG_HOOK.with(|h| h.set(Some(f)));
}

/// Queries the installed [`JsonLastErrorMsgFn`].
#[inline]
pub(crate) fn json_last_error_msg_in_place() -> Option<Value> {
    let f = JSON_LAST_ERROR_MSG_HOOK
        .try_with(std::cell::Cell::get)
        .ok()
        .flatten()?;
    Some(f())
}

/// Hook installed by the filter extension for `filter_has_var(int $input_type, string $var_name)`.
/// Returns `Some(bool)` when the requested storage is already materialized; `None` falls back to
/// the framed handler (for auto-global JIT or invalid `input_type` ValueError).
pub type FilterHasVarFn = fn(i64, &[u8]) -> Option<bool>;

/// Installs the filter extension's [`FilterHasVarFn`].
pub fn set_filter_has_var_hook(f: FilterHasVarFn) {
    FILTER_HAS_VAR_HOOK.with(|h| h.set(Some(f)));
}

/// Queries the installed [`FilterHasVarFn`].
#[inline]
pub(crate) fn filter_has_var_in_place(ty: i64, name: &[u8]) -> Option<bool> {
    let f = FILTER_HAS_VAR_HOOK
        .try_with(std::cell::Cell::get)
        .ok()
        .flatten()?;
    f(ty, name)
}

/// Installs the intl extension's [`IntlInPlaceFn`].
pub fn set_intl_in_place_hook(f: IntlInPlaceFn) {
    INTL_HOOK.with(|h| h.set(Some(f)));
}

/// The installed [`IntlInPlaceFn`]'s answer; `None` without one.
#[inline]
pub(crate) fn intl_in_place(vm: &Vm, op: u8, args: &[&Value]) -> Option<Value> {
    let f = INTL_HOOK.try_with(std::cell::Cell::get).ok().flatten()?;
    f(vm, op, args)
}

/// The functions of a file's name [`FileInPlaceFn`] runs (its second argument).
pub mod file_fn {
    /// `realpath()`.
    pub const REALPATH: u8 = 0;
    /// `file_exists()`.
    pub const EXISTS: u8 = 1;
    /// `is_file()`.
    pub const IS_FILE: u8 = 2;
    /// `is_dir()`.
    pub const IS_DIR: u8 = 3;
    /// `is_link()`.
    pub const IS_LINK: u8 = 4;
    /// `is_readable()`.
    pub const IS_READABLE: u8 = 5;
    /// `is_writable()`, `is_writeable()`.
    pub const IS_WRITABLE: u8 = 6;
    /// `filesize()`.
    pub const FILESIZE: u8 = 7;
    /// `filemtime()`.
    pub const FILEMTIME: u8 = 8;
    /// `stat()`.
    pub const STAT: u8 = 9;
    /// `lstat()`.
    pub const LSTAT: u8 = 10;
}

/// A function of a file's name ([`file_fn`]) run without a call frame,
/// installed by the streams extension: its result, or `None` where the call
/// may report something, throw or run PHP code (a stream wrapper), which the
/// framed call then does.
pub type FileInPlaceFn = fn(&Vm, u8, &ZStr) -> Option<Value>;

thread_local! {
    static FILE_HOOK: std::cell::Cell<Option<FileInPlaceFn>> =
        const { std::cell::Cell::new(None) };
}

/// Installs the streams extension's [`FileInPlaceFn`].
pub fn set_file_in_place_hook(f: FileInPlaceFn) {
    FILE_HOOK.with(|h| h.set(Some(f)));
}

/// The installed [`FileInPlaceFn`]'s answer; `None` without one.
#[inline]
pub(crate) fn file_in_place(vm: &Vm, op: u8, path: &ZStr) -> Option<Value> {
    let f = FILE_HOOK.try_with(std::cell::Cell::get).ok().flatten()?;
    f(vm, op, path)
}

/// Hook installed by the streams extension for `http_get_last_response_headers()`.
pub type HttpLastHeadersFn = fn() -> Value;

thread_local! {
    static HTTP_LAST_HEADERS_HOOK: std::cell::Cell<Option<HttpLastHeadersFn>> =
        const { std::cell::Cell::new(None) };
}

/// Installs the streams extension's `http_get_last_response_headers()` hook.
pub fn set_http_last_headers_hook(f: HttpLastHeadersFn) {
    HTTP_LAST_HEADERS_HOOK.with(|h| h.set(Some(f)));
}

/// The installed `http_get_last_response_headers()` hook's answer.
#[inline]
pub(crate) fn http_last_headers() -> Option<Value> {
    let f = HTTP_LAST_HEADERS_HOOK
        .try_with(std::cell::Cell::get)
        .ok()
        .flatten()?;
    Some(f())
}

/// The local UTC offset (seconds east of UTC) and DST flag at a
/// timestamp, installed by the date extension: `gettimeofday()` and the
/// log formats then ask it directly instead of calling `date('Z I')`
/// through the VM (a whole framed call, ~700ns, for two integers).
pub type LocaltimeOffsetFn = fn(vm: &mut Vm, ts: i64) -> Option<(i64, bool)>;

thread_local! {
    static LOCALTIME_OFFSET_HOOK: std::cell::Cell<Option<LocaltimeOffsetFn>> =
        const { std::cell::Cell::new(None) };
}

/// Installs the date extension's [`LocaltimeOffsetFn`].
pub fn set_localtime_offset_hook(f: LocaltimeOffsetFn) {
    LOCALTIME_OFFSET_HOOK.with(|h| h.set(Some(f)));
}

/// The installed [`LocaltimeOffsetFn`]'s answer for `ts`; `None` without
/// one (no date extension: the caller falls back to `date('Z I')`).
#[must_use]
pub fn localtime_offset_hook() -> Option<LocaltimeOffsetFn> {
    LOCALTIME_OFFSET_HOOK.with(std::cell::Cell::get)
}

/// Installs the request input parser of an extension (see
/// [`RequestInputFn`]).
pub fn set_request_input_hook(f: RequestInputFn) {
    REQUEST_INPUT_HOOK.with(|h| h.set(Some(f)));
}

/// The installed request input parser, for SAPIs that register request
/// variables.
#[must_use]
pub fn request_input_hook() -> Option<RequestInputFn> {
    REQUEST_INPUT_HOOK.with(std::cell::Cell::get)
}

/// The multibyte callbacks of the `multipart/form-data` parser
/// (`php_rfc1867_set_multibyte_callbacks()`): mbstring's, for one request
/// with `mbstring.encoding_translation`. The parser then splits header
/// words a character at a time and converts field names, file names and
/// values from the detected input encoding to the internal encoding.
pub trait Rfc1867Translation {
    /// `zend_multibyte_encoding_detector()` over one part header line with
    /// the HTTP input encodings as the detect order: the result becomes the
    /// input encoding (`mbuff->input_encoding`), none included.
    fn detect(&mut self, line: &[u8]);
    /// `php_mb_mbchar_bytes()` in the input encoding: the byte length of
    /// the character starting with `lead` (1 without an input encoding).
    fn input_char_len(&self, lead: u8) -> usize;
    /// `php_mb_mbchar_bytes()` in the internal encoding (the file name's
    /// basename is taken after the conversion).
    fn internal_char_len(&self, lead: u8) -> usize;
    /// `zend_multibyte_encoding_converter()` from the input encoding to the
    /// internal encoding; `None` without an input encoding (the bytes stay).
    fn convert(&mut self, s: &[u8]) -> Option<Vec<u8>>;
}

/// Creates the request's [`Rfc1867Translation`], or `None` when encoding
/// translation is off (`php_rfc1867_encoding_translation()`).
pub type Rfc1867TranslationFn = fn(&mut Vm) -> Option<Box<dyn Rfc1867Translation>>;

thread_local! {
    static RFC1867_TRANSLATION_HOOK: std::cell::Cell<Option<Rfc1867TranslationFn>> =
        const { std::cell::Cell::new(None) };
}

/// Installs the multipart parser's multibyte callbacks of an extension
/// (see [`Rfc1867Translation`]).
pub fn set_rfc1867_translation_hook(f: Rfc1867TranslationFn) {
    RFC1867_TRANSLATION_HOOK.with(|h| h.set(Some(f)));
}

/// The installed multipart translation, for SAPIs that parse
/// `multipart/form-data` bodies.
#[must_use]
pub fn rfc1867_translation_hook() -> Option<Rfc1867TranslationFn> {
    RFC1867_TRANSLATION_HOOK.with(std::cell::Cell::get)
}

/// Why an [`IniModifyFn`] runs (`ZEND_INI_STAGE_*`), read with
/// [`Vm::ini_modify_stage`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IniStage {
    /// `ini_set()` / `ini_alter()` (`ZEND_INI_STAGE_RUNTIME`).
    #[default]
    Runtime,
    /// `ini_restore()`: C's handlers see `ZEND_INI_STAGE_RUNTIME`, here
    /// they are also told that the value is a restored one.
    Restore,
    /// The end of the request (`ZEND_INI_STAGE_DEACTIVATE`): the value is
    /// restored whatever the handler answers.
    Deactivate,
    /// `ZEND_INI_STAGE_SHUTDOWN`, at which `mod_php` restores what the
    /// configuration of an include set.
    Shutdown,
    /// Per-directory configuration applied at request start, e.g. `mod_php`'s
    /// `php_value` in `<Directory>` (`ZEND_INI_STAGE_ACTIVATE`).
    Activate,
    /// The same from an `.htaccess` file (`ZEND_INI_STAGE_HTACCESS`).
    Htaccess,
}

/// When a worker hook runs ([`ModuleBuilder::on_worker_request`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerPhase {
    /// A client's request is about to start.
    Begin,
    /// It ended, its session written; output still goes to its client.
    End,
    /// After [`WorkerPhase::End`], with the INI directives back at the
    /// worker script's values: for state an INI handler writes too.
    IniRestored,
}

/// A native extension module.
static CHILD_INIT_HOOK: std::sync::OnceLock<fn()> = std::sync::OnceLock::new();

/// Installs the body of [`php_child_init`]: the SAPI binary, which knows
/// its extensions, calls each one's [`Extension::child_init`].
pub fn set_child_init_hook(f: fn()) {
    let _ = CHILD_INIT_HOOK.set(f);
}

/// `php_child_init()`: in a process just forked to serve requests or run
/// code, each extension's `child_init_func` (GH-22616).
pub fn php_child_init() {
    if let Some(f) = CHILD_INIT_HOOK.get() {
        f();
    }
}

pub trait Extension {
    /// The extension name as reported by `get_loaded_extensions()`
    /// (`"ctype"`, `"json"`, ...).
    fn name(&self) -> &'static str;

    /// Registers functions, constants, INI entries and classes (`MINIT`).
    fn register(&self, module: &mut ModuleBuilder<'_>);

    /// `child_init_func`: run once in each process forked to serve requests
    /// or run code (`php_child_init()`: php-fpm's workers, `pcntl_fork()`,
    /// the workers of `php -S` and php-cgi).
    fn child_init(&self) {}

    /// Process-wide `MINIT` work of a SAPI that forks its workers before any
    /// request (`php -S` with `PHP_CLI_SERVER_WORKERS`): run once, before
    /// the fork, with the INI settings the SAPI starts from (`-d` and its own
    /// defaults). State made here is shared by the workers, as php-src's
    /// module startup in the parent is (opcache's shared memory).
    fn process_startup(&self, ini: &[(String, String)]) {
        let _ = ini;
    }
}

/// Registration interface handed to [`Extension::register`].
pub struct ModuleBuilder<'a> {
    vm: &'a mut Vm,
    name: &'static str,
    last_function: Option<ZStr>,
}

impl std::fmt::Debug for ModuleBuilder<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ModuleBuilder({})", self.name)
    }
}

impl<'a> ModuleBuilder<'a> {
    /// Makes the module the extension of functions `names` for Reflection
    /// (`getExtensionName()`), as in C, where each function has one module:
    /// for functions the VM also registers among its own builtins.
    pub fn own_functions(&mut self, names: &[&str]) {
        for n in names {
            let lc = ZStr::from(n.to_ascii_lowercase());
            crate::builtins::info::claim_function(&lc, self.name);
        }
    }

    /// Adds a [`QuickMethodResolverFn`]: call sites that cached one of
    /// the module's methods then ask its [`QuickMethodFn`] first.
    pub fn quick_methods(&mut self, f: QuickMethodResolverFn) {
        crate::zend_execute::add_quick_method_resolver(f);
    }

    /// Adds a [`QuickCallResolverFn`]: a call of one of the module's
    /// methods then asks its [`QuickCallFn`] first.
    pub fn quick_calls(&mut self, f: QuickCallResolverFn) {
        crate::zend_execute::add_quick_call_resolver(f);
    }

    pub(crate) fn new(vm: &'a mut Vm, name: &'static str) -> Self {
        ModuleBuilder {
            vm,
            name,
            last_function: None,
        }
    }

    /// The VM (for registrations needing other classes, e.g. parents).
    pub fn vm(&mut self) -> &mut Vm {
        self.vm
    }

    /// The extension name.
    pub fn name(&self) -> &'static str {
        self.name
    }

    /// Registers a function from a stub signature
    /// (`"name(type $param = default, ...): ret"`; `&$x` for by-reference,
    /// `...$rest` for variadics). Re-registering a name replaces it.
    pub fn function(&mut self, signature: &str, handler: NativeFn) -> &mut Self {
        let name = crate::builtins::reg_module_dynamic(self.vm, signature, handler, self.name);
        self.last_function = Some(name);
        self
    }

    /// Registers a function from a static stub signature, borrowing `&'static str`
    /// to avoid intermediate string clones during startup.
    pub fn function_static(&mut self, signature: &'static str, handler: NativeFn) -> &mut Self {
        let name = crate::builtins::reg_module(self.vm, signature, handler, self.name);
        self.last_function = Some(name);
        self
    }

    /// Marks the function registered last as `#[\Deprecated]`
    /// (`since`/`message` may be empty): calls emit
    /// `Deprecated: Function f() is deprecated since 8.4, message` before
    /// argument parsing.
    pub fn deprecated(&mut self, since: &str, message: &str) -> &mut Self {
        if let Some(lc) = &self.last_function {
            self.vm.internal_fn_gen += 1;
            if let Some(crate::func::Func::Builtin(b)) = self.vm.functions.get_mut(lc) {
                if let Some(nb) = Rc::get_mut(b) {
                    nb.flags |= crate::func::flags::DEPRECATED;
                } else {
                    let mut nb = (**b).clone();
                    nb.flags |= crate::func::flags::DEPRECATED;
                    *b = Rc::new(nb);
                }
            }
            let since_z = (!since.is_empty()).then(|| ZStr::from(since));
            let msg_z = (!message.is_empty()).then(|| ZStr::from(message));
            let suffix = crate::attrs::format_suffix(since_z.as_ref(), msg_z.as_ref());
            self.vm.builtin_deprecations.insert(lc.clone(), suffix);
        }
        self
    }

    /// Marks the function registered last so that its argument-parsing
    /// errors (arity, type) leave the exception's backtrace without
    /// argument values: ext/sodium calls
    /// `sodium_remove_param_values_from_backtrace(EG(exception))` when
    /// `zend_parse_parameters` fails.
    pub fn scrub_arg_error_trace(&mut self) -> &mut Self {
        if let Some(lc) = &self.last_function {
            self.vm.internal_fn_gen += 1;
            if let Some(crate::func::Func::Builtin(b)) = self.vm.functions.get_mut(lc) {
                if let Some(nb) = Rc::get_mut(b) {
                    nb.flags |= crate::func::flags::SCRUB_ARG_ERROR_TRACE;
                } else {
                    let mut nb = (**b).clone();
                    nb.flags |= crate::func::flags::SCRUB_ARG_ERROR_TRACE;
                    *b = Rc::new(nb);
                }
            }
        }
        self
    }

    /// Gives the function registered last `f`, run before its arguments
    /// are parsed (see [`BeforeArgsFn`]).
    pub fn before_args(&mut self, f: BeforeArgsFn) -> &mut Self {
        if let Some(lc) = &self.last_function {
            if let Some(crate::func::Func::Builtin(b)) = self.vm.functions.get(lc) {
                b.set_before_args(f);
            }
        }
        self
    }

    /// Registers `alias` for an already registered function.
    pub fn alias(&mut self, alias: &str, target: &str) -> &mut Self {
        crate::builtins::alias(self.vm, alias, &target.to_ascii_lowercase());
        self
    }

    /// Defines a global constant.
    pub fn constant(&mut self, name: &str, value: Value) -> &mut Self {
        let n = ZStr::from(name);
        // `zend_register_constant()` keys the table by the canonical name
        // (namespace lowercased) and keeps the declared spelling for
        // display.
        let key = crate::classlink::constant_table_key(&n);
        let is_new = self.vm.constants.insert(key.clone(), value).is_none();
        if is_new && key != n {
            self.vm.const_names.insert(key.clone(), n.clone());
        }
        crate::builtins::info::note_constant(&key, self.name, is_new);
        self
    }

    /// Defines a deprecated global constant: reading it emits
    /// `Deprecated: Constant NAME is deprecated since X, message`
    /// (`since`/`message` may be empty).
    pub fn constant_deprecated(
        &mut self,
        name: &str,
        value: Value,
        since: &str,
        message: &str,
    ) -> &mut Self {
        let n = ZStr::from(name);
        let key = crate::classlink::constant_table_key(&n);
        let is_new = self.vm.constants.insert(key.clone(), value).is_none();
        if is_new && key != n {
            self.vm.const_names.insert(key.clone(), n.clone());
        }
        crate::builtins::info::note_constant(&key, self.name, is_new);
        let suffix =
            crate::attrs::format_suffix(Some(&ZStr::from(since)), Some(&ZStr::from(message)));
        // The deprecation is raised under the table key; the message names
        // the declared spelling (`const_names`).
        self.vm.deprecated_constants.insert(key, suffix);
        self
    }

    /// Registers an INI directive. Values given with `-d` before startup
    /// apply; what their handler reports on them (an invalid quantity, …)
    /// is kept in [`Vm::module_diagnostics`] for the SAPI.
    pub fn ini(&mut self, directive: IniDirective) -> &mut Self {
        let mut sink: Vec<php_support::Diagnostic> = Vec::new();
        self.vm.ini.register(directive, &mut sink);
        self.vm.module_diagnostics.append(&mut sink);
        self
    }

    /// Registers a named output handler usable as `ob_start('name')`
    /// without being a function (`ob_gzhandler`, `ob_iconv_handler`).
    pub fn output_handler(&mut self, name: &str, f: OutputHandlerFn) -> &mut Self {
        self.output_handler_with_init(name, f, None)
    }

    /// Registers an alias with a constructor for its per-handler state.
    pub fn output_handler_with_init(
        &mut self,
        name: &str,
        f: OutputHandlerFn,
        init: Option<OutputHandlerInitFn>,
    ) -> &mut Self {
        self.vm
            .output_handler_aliases
            .insert(ZStr::from(name), OutputHandlerAlias { handler: f, init });
        self
    }

    /// Registers a module's ordered conflict check for this exact name.
    pub fn output_handler_conflict(
        &mut self,
        name: &str,
        check: OutputHandlerConflictFn,
    ) -> &mut Self {
        self.vm
            .output_handler_conflicts
            .insert(ZStr::from(name), check);
        self
    }

    /// Refreshes request settings before this internal handler runs.
    pub fn output_handler_hook(&mut self, name: &str, hook: OutputHandlerHookFn) -> &mut Self {
        self.vm.output_handler_hooks.insert(ZStr::from(name), hook);
        self
    }

    /// Registers the module's `phpinfo()` section (`PHP_MINFO`), used by
    /// `phpinfo()` and `ReflectionExtension::info()`.
    pub fn info(&mut self, f: ModuleInfoFn) -> &mut Self {
        self.vm.module_info.push((self.name.to_string(), f));
        self
    }

    /// Registers an `on_modify` handler for INI directive `name` (validate
    /// or react to `ini_set()`/`ini_restore()`; see [`IniModifyFn`]).
    pub fn ini_on_modify(&mut self, name: &str, f: IniModifyFn) -> &mut Self {
        self.vm.ini_modify_hooks.insert(name.to_string(), f);
        self
    }

    /// Registers a callback run at request shutdown, after shutdown
    /// functions and destructors, before output is flushed (`RSHUTDOWN`).
    pub fn on_request_shutdown(&mut self, f: fn(&mut Vm)) -> &mut Self {
        self.vm.shutdown_hooks.push(f);
        self
    }

    /// Registers a callback that closes resources of the request
    /// (`zend_close_rsrc_list()`): run when every module's request shutdown
    /// is done and the headers are sent, so that the script's
    /// `header_register_callback()` still finds its streams open.
    pub fn on_close_resources(&mut self, f: fn(&mut Vm)) -> &mut Self {
        self.vm.close_resources_hooks.push(f);
        self
    }

    /// Registers a callback run when every module's request shutdown is
    /// done, the headers are sent and the resources closed
    /// (`post_deactivate_func`): no code of the request runs after it, and
    /// its constants are gone.
    pub fn on_post_deactivate(&mut self, f: fn(&mut Vm)) -> &mut Self {
        self.vm.post_deactivate_hooks.push(f);
        self
    }

    /// Registers a callback for [`module_shutdown`].
    pub fn on_module_shutdown(&mut self, f: fn()) -> &mut Self {
        MODULE_SHUTDOWN_HOOKS.with_borrow_mut(|hooks| {
            // (A thread that makes several VMs registers the modules again.)
            if !hooks.iter().any(|&h| std::ptr::fn_addr_eq(h, f)) {
                hooks.push(f);
            }
        });
        self
    }

    /// Registers a callback run before and after each request a
    /// long-running worker script handles. The worker's own request goes on,
    /// so neither `RSHUTDOWN` nor `RINIT` runs between two clients: what one
    /// client's request leaves in the extension must be dropped here, and
    /// what the worker script set up before its first request kept.
    pub fn on_worker_request(&mut self, f: fn(&mut Vm, WorkerPhase)) -> &mut Self {
        self.vm.worker_hooks.push(f);
        self
    }

    /// Registers a callback run once all extensions are registered
    /// (`MINIT` work that needs other modules' classes or functions).
    pub fn on_module_startup(&mut self, f: fn(&mut Vm)) -> &mut Self {
        self.vm.module_startup_hooks.push(f);
        self
    }

    /// Registers a callback run at request startup, before the script
    /// (`RINIT`): reset per-request state here.
    pub fn on_request_startup(&mut self, f: fn(&mut Vm)) -> &mut Self {
        self.vm.startup_hooks.push(f);
        self
    }

    /// Installs the multipart upload observer (`php_rfc1867_callback`,
    /// which ext/session sets at `MINIT`); SAPIs call it while parsing a
    /// `multipart/form-data` body, before `RINIT`.
    pub fn on_rfc1867(&mut self, f: Rfc1867Fn) -> &mut Self {
        self.vm.rfc1867_callback = Some(f);
        self
    }

    /// Marks the registered class `name` as an internal attribute
    /// (`zend_mark_internal_attribute`): `flags` are `Attribute::TARGET_*`
    /// (`| IS_REPEATABLE`), validated at compile time like the core
    /// attributes; `validator` returns the compile error for a target.
    pub fn internal_attribute(
        &mut self,
        name: &str,
        flags: u32,
        validator: Option<ExtAttributeValidator>,
    ) -> &mut Self {
        crate::compiler::attrs::register_internal_attribute(name, flags, validator);
        self
    }

    /// Starts a class definition; call [`ClassBuilder::register`] with
    /// [`ModuleBuilder::vm`] to finish it.
    pub fn class(&mut self, name: &str) -> ClassBuilder {
        ClassBuilder::new(name)
    }
}

/// What [`NativeIterator::quick_fetch`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuickFetch {
    /// Nothing: this step is not one for the iterator's state alone,
    /// nothing has moved, and [`NativeIterator::fetch`] is called.
    No,
    /// The step, to the end of the iteration.
    End,
    /// The step, the element's value (and key) written.
    Item,
}

/// A native iterator returned by [`ClassHooks::get_iterator`] (the
/// `get_iterator` object handler) for `foreach` over native objects.
pub trait NativeIterator {
    /// Moves to the first element.
    fn rewind(&mut self, vm: &mut Vm) -> VmResult<()>;
    /// Whether the current position is valid.
    fn valid(&mut self, vm: &mut Vm) -> VmResult<bool>;
    /// The current value.
    fn current(&mut self, vm: &mut Vm) -> VmResult<Value>;
    /// The current key.
    fn key(&mut self, vm: &mut Vm) -> VmResult<Value>;
    /// Advances.
    fn next(&mut self, vm: &mut Vm) -> VmResult<()>;
    /// `get_current_data` as `InternalIterator::current()` calls it,
    /// without a validity check of its own. The default asks
    /// [`NativeIterator::valid`] first (`NULL` past the end); iterators
    /// whose `current` is safe at any position override it.
    fn current_data(&mut self, vm: &mut Vm) -> VmResult<Value> {
        if self.valid(vm)? {
            self.current(vm)
        } else {
            Ok(Value::Null)
        }
    }
    /// One `FE_FETCH` step: advances first when `advance`, then returns
    /// `None` at the end, else the current value and, when `want_key`,
    /// the current key. The default runs `next`, `valid`, `current` and
    /// `key` in turn; iterators that can do it in one pass override it.
    fn fetch(
        &mut self,
        vm: &mut Vm,
        advance: bool,
        want_key: bool,
    ) -> VmResult<Option<(Value, Option<Value>)>> {
        if advance {
            self.next(vm)?;
        }
        if !self.valid(vm)? {
            return Ok(None);
        }
        let v = self.current(vm)?;
        let k = if want_key { Some(self.key(vm)?) } else { None };
        Ok(Some((v, k)))
    }
    /// [`NativeIterator::fetch`] for a step that needs nothing of the VM
    /// (it runs no PHP code and cannot fail): the element's value goes to
    /// `value` and, when one is asked for, its key to `key`. `foreach`
    /// takes such a step where the iterator is stored.
    fn quick_fetch(
        &mut self,
        _advance: bool,
        _value: &mut Value,
        _key: Option<&mut Value>,
    ) -> QuickFetch {
        QuickFetch::No
    }
    /// `get_gc`: the object the iterator holds a handle of. `None` as C's
    /// `NULL`: a cycle through the iterator is not collected.
    fn gc_object(&self) -> Option<&Obj> {
        None
    }
    /// The `dtor` handler, run when the `InternalIterator` wrapping the
    /// iterator is destroyed; for an iterator with [`Self::has_dtor`].
    fn dtor(&mut self, _vm: &mut Vm) -> VmResult<()> {
        Ok(())
    }
    /// Whether [`Self::dtor`] does something. An `InternalIterator` around
    /// any other iterator is freed as soon as its last holder lets go, not
    /// when the destructors that are due run.
    fn has_dtor(&self) -> bool {
        false
    }
}

/// Reads one property a class's native handlers answer for
/// ([`ClassHooks::native_read`]): what `read_property` gives for its name,
/// `None` when that declines. It runs no user code and does not depend on
/// the kind of read.
pub type NativeRead = fn(&Obj) -> Option<Value>;

/// Object handlers of a native class (`zend_object_handlers`). Every hook
/// is optional; `Ok(None)` from a hook means "use the default behaviour".
/// Hooks are inherited by subclasses (including user classes).
#[derive(Clone, Default)]
#[allow(clippy::type_complexity)]
pub struct ClassHooks {
    /// Called when an instance is created (before any constructor), to set
    /// up internal state with [`crate::object::set_internal`].
    pub create: Option<fn(&mut Vm, &Obj) -> VmResult<()>>,
    /// `clone_obj`: copy internal state from `old` to `new`.
    pub clone: Option<fn(&mut Vm, &Obj, &Obj) -> VmResult<()>>,
    /// `clone_obj` of a class whose handler calls
    /// `zend_objects_clone_members()` (and so `__clone()`) before it copies
    /// the internal state: `create` has run on `new`, `__clone()` sees it
    /// uninitialised, and this copies the state, even when `__clone()` threw.
    pub clone_after: Option<fn(&Obj, &Obj)>,
    /// `get_properties_for` (`var_dump`, `(array)`, `serialize`, ...).
    pub properties_for: Option<fn(&mut Vm, &Obj, PropertyPurpose) -> VmResult<Option<ZArray>>>,
    /// `compare` (both operands, at least one is an instance).
    pub compare: Option<fn(&mut Vm, &Value, &Value) -> VmResult<Option<i32>>>,
    /// `cast_object`.
    pub cast: Option<fn(&mut Vm, &Obj, CastTarget) -> VmResult<Option<Value>>>,
    /// `do_operation` (operator overloading).
    pub do_operation: Option<fn(&mut Vm, BinaryOp, &Value, &Value) -> VmResult<Option<Value>>>,
    /// `count_elements`.
    pub count: Option<fn(&mut Vm, &Obj) -> VmResult<Option<i64>>>,
    /// `read_property`; `Ok(None)` falls back to the standard handler.
    pub read_property: Option<fn(&mut Vm, &Obj, &ZStr) -> VmResult<Option<Value>>>,
    /// `write_property`; returns `true` if handled.
    pub write_property: Option<fn(&mut Vm, &Obj, &ZStr, &Value) -> VmResult<bool>>,
    /// `has_property(check_empty)`: `Ok(Some(true))` means "set and not
    /// null" (`isset`) or, with `check_empty`, "set and not empty" — the
    /// same convention as `has_dimension`. `Ok(None)` falls back.
    pub has_property: Option<fn(&mut Vm, &Obj, &ZStr, bool) -> VmResult<Option<bool>>>,
    /// `unset_property`; returns `true` if handled.
    pub unset_property: Option<fn(&mut Vm, &Obj, &ZStr) -> VmResult<bool>>,
    /// The names the property handlers above answer for themselves, when
    /// the class can list them all: for every other name they decline,
    /// whatever the object holds, as a php-src handler does that hands the
    /// name on to `zend_std_read_property`/`zend_std_write_property` with
    /// the cache slot (`date_interval_read_property`). With the list, a
    /// declared property of another name is cached at its site as a class's
    /// without handlers is, a listed name's read calls `read_property` at
    /// once, and a listed name has no place a reference could point at
    /// (`get_property_ptr_ptr` returning NULL). `read_property` must not
    /// run user code for a listed name.
    pub native_props: Option<&'static [&'static [u8]]>,
    /// For a class with [`Self::native_props`]: the function `read_property`
    /// reads the listed name with, `None` for a name without one of its
    /// own. A site that read the name keeps it and calls it at once.
    pub native_read: Option<fn(&ZStr) -> Option<NativeRead>>,
    /// For a class whose property handlers depend on the object
    /// (`ARRAY_AS_PROPS`): whether they decline every name of this one, so
    /// that its properties are the standard handlers'. It must not run
    /// user code.
    pub standard_props: Option<fn(&Obj) -> bool>,
    /// `read_dimension` (`$o[$k]`); `Ok(None)` falls back to `ArrayAccess`.
    pub read_dimension: Option<fn(&mut Vm, &Obj, &Value) -> VmResult<Option<Value>>>,
    /// Whether `read_dimension` implements `BP_VAR_IS` itself
    /// ([`DimensionCtx::Is`]: quiet for missing offsets). Otherwise quiet
    /// reads (`??`, nested `isset()`) ask `has_dimension` first.
    pub read_dimension_is: bool,
    /// `write_dimension` (`$o[$k] = $v`, key `None` for `$o[] = $v`).
    pub write_dimension: Option<fn(&mut Vm, &Obj, Option<&Value>, &Value) -> VmResult<bool>>,
    /// `has_dimension` (`isset`/`empty`, with `check_empty`).
    pub has_dimension: Option<fn(&mut Vm, &Obj, &Value, bool) -> VmResult<Option<bool>>>,
    /// `$o[$k] = $v` (key `None` for `$o[] = $v`) done on the object's
    /// state alone, for a value that is no reference: `true` when it
    /// stored what `write_dimension` would have, `false` when it did
    /// nothing and `write_dimension` has to. It must not raise, throw or
    /// call back into the VM, and it sees itself to it that no method of
    /// a user class is due the call (subclasses inherit the hooks).
    pub quick_write_dimension: Option<fn(&Obj, Option<&Value>, &Value) -> bool>,
    /// `has_dimension` answered from the object's state alone, under
    /// `quick_write_dimension`'s rules: `None` when `has_dimension` has
    /// to answer.
    pub quick_has_dimension: Option<fn(&Obj, &Value, bool) -> Option<bool>>,
    /// A plain read `$o[$k]` (not `??`, not for writing) answered from
    /// the object's state alone, under the same rules: the element's
    /// value, never a reference; `None` when `read_dimension` has to
    /// answer.
    pub quick_read_dimension: Option<fn(&Obj, &Value) -> Option<Value>>,
    /// `unset_dimension`.
    pub unset_dimension: Option<fn(&mut Vm, &Obj, &Value) -> VmResult<bool>>,
    /// `get_iterator` for `foreach` (by-reference flag given).
    pub get_iterator: Option<fn(&mut Vm, &Obj, bool) -> VmResult<Box<dyn NativeIterator>>>,
    /// Serialization (`__serialize`-like array); `Ok(None)` falls back.
    pub serialize: Option<fn(&mut Vm, &Obj) -> VmResult<Option<ZArray>>>,
    /// Unserialization from the array produced by `serialize`.
    pub unserialize: Option<fn(&mut Vm, &Obj, ZArray) -> VmResult<bool>>,
    /// `get_constructor`: runs before the constructor on `new`; throw
    /// here for classes that cannot be constructed ("Cannot directly
    /// construct X, use `Y()`").
    pub get_constructor: Option<fn(&mut Vm, &Obj) -> VmResult<()>>,
    /// `dtor_obj`: runs when the object is released (and at shutdown),
    /// after the class's `__destruct` if it has one. Classes without it
    /// (and without `__destruct`) pay nothing when their objects die.
    pub destruct: Option<fn(&mut Vm, &Obj) -> VmResult<()>>,
    /// `destruct` runs before the class's `__destruct` instead of after it
    /// (`xmlwriter_object_dtor`).
    pub destruct_first: bool,
    /// `interface_gets_implemented` (set on an interface): called with
    /// each class that implements it, when the class is linked.
    pub interface_gets_implemented: Option<fn(&mut Vm, &Rc<Class>) -> VmResult<()>>,
    /// `get_properties`: the property table seen by object `foreach` and
    /// by `get_object_vars()` when `properties_for` falls back.
    /// `Ok(None)` falls back to the standard handler.
    pub get_properties: Option<fn(&mut Vm, &Obj) -> VmResult<Option<ZArray>>>,
    /// `get_method`: runs before `$obj->m()` resolves the method (also for
    /// user methods of subclasses); throw to refuse the call.
    pub get_method: Option<fn(&mut Vm, &Obj, &ZStr) -> VmResult<()>>,
    /// A `get_method` that resolves names missing from the class to the
    /// methods of another object (`spl_dual_it_get_method`: the inner
    /// iterator): that object. Consulted by method calls, callables and
    /// `method_exists()` on an object whose class has no `__call`; the call
    /// is then that object's. `Ok(None)` when there is none.
    pub forward_methods_to: Option<fn(&mut Vm, &Obj) -> VmResult<Option<Obj>>>,
    /// The part of a `get_method` handler that finds methods outside the
    /// class's method table, after `zend_std_get_method` found neither a
    /// method of that name nor a `__call` (`dbh_method_get`: PDO's
    /// per-driver methods from `pdo_hash_methods`). Consulted by method
    /// calls, callables (`is_callable()`, `call_user_func()`,
    /// `Closure::fromCallable()`) and `method_exists()` on an object of
    /// the class itself (not for `parent::` lookups), never by
    /// `get_class_methods()` or reflection. Build the method with
    /// [`native_method`]; it must be public and non-static.
    pub extra_method: Option<fn(&mut Vm, &Obj, &ZStr) -> Option<Rc<Method>>>,
    /// `get_property_ptr_ptr` for `$o->p = &$v`: runs before the property
    /// slot is bound to the reference given; `true` when the handler has
    /// bound a place of its own to it, throw to refuse. (Other reference
    /// fetches ask [`ClassHooks::read_property`] with [`PropCtx::Ref`].)
    pub get_property_ptr_ptr: Option<fn(&mut Vm, &Obj, &ZStr, &Value) -> VmResult<bool>>,
}

impl ClassHooks {
    /// Whether none of them is about properties one by one: every access
    /// is the standard handlers', which cache what they find.
    #[inline]
    pub(crate) fn std_props(&self) -> bool {
        self.read_property.is_none()
            && self.write_property.is_none()
            && self.has_property.is_none()
            && self.unset_property.is_none()
            && self.get_property_ptr_ptr.is_none()
            && self.get_properties.is_none()
    }
}

impl ClassHooks {
    /// Whether the property `name` of `o` is the standard handlers': the
    /// class has no others, or they decline it.
    pub(crate) fn std_prop(&self, o: &Obj, name: &ZStr) -> bool {
        self.std_props()
            || self
                .native_props
                .is_some_and(|names| !names.contains(&name.as_bytes()))
            || self.standard_props.is_some_and(|f| f(o))
    }
}

impl std::fmt::Debug for ClassHooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ClassHooks")
    }
}

/// The hooks of an object's class, if any.
pub(crate) fn hooks_of(o: &Obj) -> Option<Rc<ClassHooks>> {
    crate::object::class_of(o).hooks.clone()
}

impl Vm {
    /// Runs the `get_properties` handler of `o`'s class for its side effect
    /// on the property table (a native class that fills the table lazily),
    /// for readers of the table that do not use the returned array.
    pub(crate) fn sync_native_props(&mut self, o: &Obj) -> VmResult<()> {
        if let Some(f) = crate::object::class_of(o)
            .hooks
            .as_ref()
            .and_then(|h| h.get_properties)
        {
            f(self, o)?;
        }
        Ok(())
    }
}

impl Vm {
    /// Creates a VM and registers the given extensions.
    ///
    /// It starts from the VM's own builtins only, without the `count()`
    /// and `sizeof()` the bare [`Vm::new`] adds: every function an
    /// extension provides comes from that extension (its attribution,
    /// its place in `get_extension_funcs()` and in the function table,
    /// and the special opcodes the compiler chooses for it).
    pub fn with_extensions(
        opts: &crate::VmOptions,
        stdout: Box<dyn std::io::Write>,
        extensions: &[&dyn Extension],
    ) -> Vm {
        // Room for what the builtins and the extensions register, so the
        // symbol tables do not rehash during start-up.
        let room = crate::SymbolRoom::with_extensions(extensions.len());
        let mut vm = Vm::new_core(opts, stdout, room);
        for e in extensions {
            // A module that adds to one of the engine's own (`Core`: the
            // `UPLOAD_ERR_*` constants) is not listed a second time.
            let listed = |n: &str| n.eq_ignore_ascii_case(e.name());
            if !crate::LOADED_EXTENSIONS.iter().any(|n| listed(n))
                && !vm.loaded_extensions.iter().any(|n| listed(n))
            {
                vm.loaded_extensions.push(e.name().to_string());
            }
            // Attribute the functions/classes/constants it adds to it
            // (ReflectionExtension, get_defined_constants(true)).
            crate::reflection::record_module(&vm, e.name(), true);
            let mut m = ModuleBuilder::new(&mut vm, e.name());
            e.register(&mut m);
            crate::reflection::record_module(&vm, e.name(), false);
        }
        for hook in std::mem::take(&mut vm.module_startup_hooks) {
            hook(&mut vm);
        }
        vm.disable_functions();
        vm
    }

    /// `zend_disable_functions`: functions named in `disable_functions`
    /// are removed after module startup. `exit`, `die` and `clone` cannot
    /// be disabled (the SAPI reports the "Cannot disable function"
    /// warning).
    pub(crate) fn disable_functions(&mut self) {
        let Some(list) = self.ini.get("disable_functions") else {
            crate::compiler::optimizer::set_disabled_functions(std::iter::empty());
            return;
        };
        let mut removed = Vec::new();
        for name in list
            .split(|&c| c == b',' || c == b' ' || c == b'\t')
            // `zend_disable_function` compares case-sensitively.
            .filter(|n| !n.is_empty() && !matches!(*n, b"exit" | b"die" | b"clone"))
        {
            let lc = name.to_ascii_lowercase();
            if self.functions.remove(lc.as_slice()).is_some() {
                // (The last entry has taken its place.)
                self.declared.clear();
                removed.push(lc);
                crate::func::bump_func_table_version();
                self.internal_fn_gen += 1;
            }
        }
        crate::compiler::optimizer::set_disabled_functions(removed);
    }

    /// Throws an exception of class `class` (any registered `Throwable`)
    /// with `message`. Use as `return Err(vm.throw(...))`.
    /// `zend_parse_arg_long_weak`: loose int coercion for a non-strict
    /// call (with its "Implicit conversion" deprecations); `None` when
    /// the value is not acceptable as int.
    pub fn parse_long_weak(&mut self, v: &Value) -> VmResult<Option<i64>> {
        self.parse_arg_long_weak(v)
    }

    /// The method name a native `__call`/`__callStatic` handler was
    /// invoked for (its arguments are the call's arguments, unpacked).
    pub fn magic_call_name(&self) -> Option<ZStr> {
        self.magic_call_name.clone()
    }

    /// The stage of the running `ini_on_modify` handler.
    pub fn ini_modify_stage(&self) -> IniStage {
        self.ini_stage
    }

    /// Runs the `ini_on_modify` hook of `name` at `stage` (what
    /// [`Vm::ini_modify_stage`] then reports), as `zend_alter_ini_entry_ex()`
    /// runs a directive's on-modify handler; `None` when it has none.
    pub fn run_ini_modify_hook(
        &mut self,
        name: &str,
        value: &[u8],
        stage: IniStage,
    ) -> Option<VmResult<bool>> {
        let hook = self.ini_modify_hooks.get(name).copied()?;
        self.ini_stage = stage;
        let r = hook(self, value);
        self.ini_stage = IniStage::Runtime;
        Some(r)
    }

    /// Where output started (`php_output_get_start_filename/lineno`),
    /// once anything was sent: for `headers_sent(&$file, &$line)` and
    /// "headers already sent (output started at f:l)".
    pub fn output_started(&self) -> Option<(ZStr, u32)> {
        crate::builtins::headers::output_start()
    }

    /// `sapi_add_header_ex`, through the active SAPI's header operation.
    /// CLI accepts the operation but does not retain a header list.
    pub fn add_response_header(&mut self, line: &[u8], replace: bool) -> VmResult<bool> {
        let accepted = match self.response_header_hook {
            Some(hook) => hook(self, line, replace, 0)?,
            None => crate::builtins::headers::add_response_header(self, line)?,
        };
        if accepted {
            self.note_response_header(line);
        }
        Ok(accepted)
    }

    /// Reads the active SAPI's sent state (`SG(headers_sent)`), as C's
    /// extensions read it: the field, or the SAPI's own
    /// ([`Vm::headers_sent_hook`]). No `headers_sent()` call, so no
    /// observer sees one and no call frame is made: zlib's RINIT made one
    /// before `zend_test`'s observed heap was installed, and the main
    /// script's frame, reusing it, freed it once tracing was on.
    pub fn response_headers_sent(&mut self) -> VmResult<bool> {
        Ok(match self.headers_sent_hook {
            Some(hook) => hook(self),
            None => self.headers_sent,
        })
    }

    /// Synchronizes the SAPI's MIME state, including default-header emission.
    pub fn set_response_mime_state(&mut self, mime: Option<Vec<u8>>, send_default: bool) {
        self.response_mimetype = mime;
        self.send_default_content_type = send_default;
    }

    /// Records the MIME side effects of an accepted SAPI header operation.
    /// `main/SAPI.c` retains the first MIME type even after replacements.
    pub fn note_response_header(&mut self, line: &[u8]) {
        let line = line.trim_ascii_end();
        let Some(colon) = line.iter().position(|&c| c == b':') else {
            return;
        };
        if !line[..colon].eq_ignore_ascii_case(b"Content-Type") {
            return;
        }
        let mut mime = line[colon + 1..]
            .iter()
            .copied()
            .skip_while(|&c| c == b' ')
            .collect::<Vec<_>>();
        let charset = self.ini_string("default_charset").unwrap_or_default();
        if !charset.is_empty()
            && mime.starts_with(b"text/")
            && !mime.windows(8).any(|w| w == b"charset=")
        {
            mime.extend_from_slice(b";charset=");
            mime.extend_from_slice(&charset);
        }
        if self.response_mimetype.is_none() {
            // `estrdup(mimetype)`: `len + 1` bytes, as `memory_get_usage()`
            // sees them until the request ends.
            let mut kept = Vec::with_capacity(mime.len() + 1);
            kept.extend_from_slice(&mime);
            self.response_mimetype = Some(kept);
        }
        self.send_default_content_type = false;
    }

    /// Applies MIME and Content-Length side effects of a non-CLI SAPI header.
    pub fn accepted_response_header(&mut self, line: &[u8]) -> VmResult<()> {
        self.note_response_header(line);
        if line
            .iter()
            .position(|&c| c == b':')
            .is_some_and(|colon| line[..colon].eq_ignore_ascii_case(b"Content-Length"))
        {
            crate::builtins::headers::alter_ini(self, "zlib.output_compression", b"0")?;
        }
        Ok(())
    }

    /// MIME state used by output converters, independent of CLI header lists.
    pub fn response_mimetype(&self) -> Option<Vec<u8>> {
        self.response_mimetype.clone()
    }

    /// `SG(sapi_headers).send_default_content_type`.
    pub fn sends_default_content_type(&self) -> bool {
        self.send_default_content_type
    }

    /// Clears `SG(sapi_headers).send_default_content_type`.
    pub fn clear_default_content_type(&mut self) {
        self.send_default_content_type = false;
    }

    /// The context of the running `read_property` hook call.
    pub fn property_context(&self) -> PropCtx {
        self.prop_ctx
    }

    /// The context of the running `read_dimension` hook call.
    pub fn dimension_context(&self) -> DimensionCtx {
        self.dim_ctx
    }

    /// Installs the include opener (stream wrappers for `include`).
    pub fn set_include_opener(&mut self, f: IncludeOpenerFn) {
        self.include_opener = Some(f);
        self.url_openers_only = false;
    }

    /// [`Vm::set_include_opener`] for an opener that leaves the absolute
    /// path of a file alone, unless a phar runs, the include path names a
    /// wrapper or the request replaced one
    /// (`php_streams::wrapper::has_volatile`): a script cache then answers
    /// without asking it ([`crate::include::QuickIncludeHookFn`]).
    pub fn set_url_include_opener(&mut self, f: IncludeOpenerFn) {
        self.include_opener = Some(f);
    }

    /// Installs a source filter run before compiling scripts.
    pub fn set_source_filter(&mut self, f: SourceFilterFn) {
        self.source_filter = Some(f);
    }

    /// Installs the probe telling which scripts the source filter may
    /// rewrite ([`SourceFilterProbeFn`]).
    pub fn set_source_filter_probe(&mut self, f: SourceFilterProbeFn) {
        self.source_filter_probe = Some(f);
    }

    /// Installs mbstring's request-state provider for all parser entry paths.
    pub fn set_script_encoding_provider(&mut self, f: ScriptEncodingFn) {
        self.script_encoding_provider = Some(f);
    }

    /// The `phpinfo()` section of extension `name`, if it registered one.
    pub fn module_info(&mut self, name: &str) -> Option<Vec<InfoItem>> {
        let f = self
            .module_info
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, f)| *f)?;
        Some(f(self))
    }

    /// Names of the extensions with a `phpinfo()` section, in
    /// registration order.
    pub fn modules_with_info(&self) -> Vec<String> {
        self.module_info.iter().map(|(n, _)| n.clone()).collect()
    }

    /// Registers an interrupt handler, run at the next safe point after
    /// [`crate::interrupt::request_interrupt`] (async signals, timers,
    /// client aborts — `zend_interrupt_function`).
    pub fn register_interrupt_handler(&mut self, f: crate::interrupt::InterruptFn) {
        self.interrupt_handlers.push(f);
    }

    /// Registers a native tick handler (`php_add_tick_function`), run by
    /// `declare(ticks=N)` code with fiber switching blocked.
    pub fn register_tick_handler(&mut self, f: crate::interrupt::TickFn) {
        self.tick_hooks.push(f);
    }

    /// `zend_fiber_switch_block()` / `unblock()`: Fiber switches throw
    /// "Cannot switch fibers in current execution context" meanwhile
    /// (e.g. while dispatching signal handlers).
    pub fn block_fiber_switch(&mut self, block: bool) {
        if block {
            self.fiber_switch_block += 1;
        } else {
            self.fiber_switch_block = self.fiber_switch_block.saturating_sub(1);
        }
    }

    /// Converts a runtime-layer error into a VM throw (exception object).
    #[cold]
    pub fn throw_runtime_error(&mut self, e: php_runtime::RuntimeError) -> Throw {
        self.rt_throw(e)
    }

    /// Wraps a VM throw for code returning `RtResult` (runtime hooks).
    pub fn runtime_error_from(&mut self, t: Throw) -> php_runtime::RuntimeError {
        self.to_rt(t)
    }

    /// Wraps a native iterator in an `InternalIterator` object (what
    /// `getIterator()` of a native `IteratorAggregate` returns).
    pub fn new_internal_iterator(&mut self, it: Box<dyn NativeIterator>) -> VmResult<Obj> {
        crate::weakref::new_internal_iterator(self, it)
    }

    pub fn throw(&mut self, class: &str, message: &str) -> Throw {
        self.make_throw(class, message)
    }

    /// `zend_exception_set_previous` (`Zend/zend_exceptions.c`): appends
    /// `prev` to the `previous` chain of `exc`, for a native caller that
    /// raised `exc` while `prev` was already pending.
    pub fn chain_exception(&mut self, exc: &Obj, prev: &Obj) {
        crate::exceptions::chain_previous(exc, prev);
    }

    /// `zend_update_class_constants()`: evaluates the constants, default
    /// properties and static properties of `cls` (once: a failed update is
    /// retried by the next one).
    ///
    /// # Errors
    /// The exception an initializer throws (an undefined constant, a value
    /// that does not fit a property's type).
    pub fn update_class_constants(&mut self, cls: &Rc<Class>) -> VmResult<()> {
        self.class_defaults(cls).map(drop)
    }

    /// The nesting depth a native recursion of about `frame_bytes` of C
    /// stack a level may reach before `zend_call_stack_overflowed()` would
    /// report the stack exhausted: the usable stack
    /// (`zend.max_allowed_stack_size - zend.reserved_stack_size`) over the
    /// level size.
    #[must_use]
    pub fn native_recursion_limit(&self, frame_bytes: i64) -> usize {
        crate::builtins::dump::recursion_limit(self, frame_bytes)
    }

    /// The `Error` `zend_call_stack_size_error()` throws.
    #[cold]
    pub fn stack_size_error(&mut self) -> Throw {
        crate::builtins::dump::stack_size_error(self)
    }

    /// The checks of `object_init_ex()`, for a native function that then
    /// creates the object its own way: an interface, trait, enum or
    /// abstract class cannot be instantiated, and the class's constants
    /// are evaluated ([`Vm::update_class_constants`]).
    ///
    /// # Errors
    /// The `Error` for a class that cannot be instantiated, or the
    /// exception an initializer throws.
    pub fn check_instantiable(&mut self, cls: &Rc<Class>) -> VmResult<()> {
        let kind = if cls.is_interface() {
            "interface"
        } else if cls.is_trait() {
            "trait"
        } else if cls.is_enum() {
            "enum"
        } else if cls.flags & crate::class::cflags::ABSTRACT != 0 {
            "abstract class"
        } else {
            return self.update_class_constants(cls);
        };
        Err(self.make_throw("Error", &format!("Cannot instantiate {kind} {}", cls.name)))
    }

    /// Emits a warning prefixed with the running native function
    /// (`"func(): message"`, `php_error_docref`).
    #[cold]
    pub fn php_warning(&mut self, message: &str) -> VmResult<()> {
        self.docref(crate::errors::level::WARNING, message)
    }

    /// Binary-safe [`Vm::php_warning`].
    #[cold]
    pub fn php_warning_bytes(&mut self, message: &[u8]) -> VmResult<()> {
        self.docref_bytes(crate::errors::level::WARNING, message)
    }

    /// Binary-safe docref error of any level.
    #[cold]
    pub fn php_error_bytes(&mut self, level: i64, message: &[u8]) -> VmResult<()> {
        self.docref_bytes(level, message)
    }

    /// Binary-safe [`Vm::raise`].
    #[cold]
    pub fn raise_bytes(&mut self, level: i64, message: &[u8]) -> VmResult<()> {
        self.error_bytes(level, message)
    }

    /// Emits a notice prefixed with the running native function.
    #[cold]
    pub fn php_notice(&mut self, message: &str) -> VmResult<()> {
        self.docref(crate::errors::level::NOTICE, message)
    }

    /// Emits a deprecation prefixed with the running native function.
    #[cold]
    pub fn php_deprecated(&mut self, message: &str) -> VmResult<()> {
        self.docref(crate::errors::level::DEPRECATED, message)
    }

    /// Emits an error of any level without a function prefix
    /// (`zend_error`).
    #[cold]
    pub fn raise(&mut self, level: i64, message: &str) -> VmResult<()> {
        self.error(level, message)
    }

    /// Coerces argument `n` in place to its parameter's declared type, as
    /// the generic argument handling does for a checked parameter: the
    /// caller's `strict_types`, the "Passing null to parameter" and
    /// "Implicit conversion" deprecations, and the "must be of type T, U
    /// given" `TypeError`.
    ///
    /// For a parameter marked `@unchecked` in a signature whose function
    /// parses an earlier argument itself: php-src's
    /// `ZEND_PARSE_PARAMETERS_START` parses the arguments in order and
    /// stops at the first failure (`Zend/zend_API.h`), so a later argument's
    /// deprecation must not come before an earlier argument's error. The
    /// handler checks the earlier argument, then calls this for each later
    /// one, in order. An argument not passed, or a parameter without a type,
    /// is left as it is.
    pub fn coerce_unchecked_arg(&mut self, a: &mut Args, n: usize) -> VmResult<()> {
        let Some(b) = a.func.clone() else {
            return Ok(());
        };
        if !a.has(n) {
            return Ok(());
        }
        let Some(p) = b.params.get(n).or_else(|| {
            b.params
                .last()
                .filter(|p| p.variadic && n >= b.params.len())
        }) else {
            return Ok(());
        };
        let Some(ty) = p.ty.as_ref() else {
            return Ok(());
        };
        // `ZEND_ARG_USES_STRICT_TYPES()`: the frame below the builtin's own.
        let (strict, scope) = if let Some(s) = self.zend_internal_caller_strict() {
            (s, None)
        } else {
            let depth = self.frames.len();
            let s = depth >= 2
                && self.frames.get(depth - 2).is_some_and(|f| {
                    f.kind() != crate::vm::FrameKind::Builtin && f.code().strict_types
                });
            let sc = self.frames.last().and_then(|f| f.scope().cloned());
            (s, sc)
        };
        let mut v = a.at(n);
        let ok = {
            let ctx = crate::typecheck::TypeCtx {
                scope: scope.as_ref(),
                called: None,
                strict,
                internal_arg: Some(crate::typecheck::InternalArg {
                    func: &b,
                    argn: n + 1,
                    param: &p.name,
                }),
            };
            self.verify_type(ty, &mut v, &ctx)?
        };
        if !ok {
            let fname = self.func_display(&Func::Builtin(b.clone()), scope.as_ref());
            let msg = format!(
                "{fname}(): Argument #{} (${}) must be of type {}, {} given",
                n + 1,
                p.name.to_string_lossy(),
                ty.to_php_string(),
                crate::typecheck::given_type(&v)
            );
            return Err(self.make_throw("TypeError", &msg));
        }
        if let Some(slot) = a.values.get_mut(n) {
            match slot.kind() {
                Kind::Reference(r) => {
                    r.set(v);
                }
                _ => *slot = v,
            }
        }
        Ok(())
    }

    /// `zval_get_string` (may call `__toString`, warns for arrays).
    pub fn value_to_string(&mut self, v: &Value) -> VmResult<ZStr> {
        self.to_zstr(v)
    }

    /// `zval_get_long`.
    pub fn value_to_int(&mut self, v: &Value) -> VmResult<i64> {
        self.to_long(v)
    }

    /// `zval_get_double`.
    pub fn value_to_float(&mut self, v: &Value) -> VmResult<f64> {
        self.to_double(v)
    }

    /// `zend_is_true`.
    pub fn value_to_bool(&mut self, v: &Value) -> VmResult<bool> {
        self.to_bool(v)
    }

    /// `zend_is_callable`.
    pub fn is_callable(&mut self, v: &Value) -> bool {
        self.is_callable_value(v)
    }

    /// Calls a method by name on an object.
    ///
    /// The method found for a class and name is remembered: an extension
    /// calling the same method of objects of one class over and over
    /// (SPL's `FilterIterator` calling `accept()` for every element) looks
    /// it up once, where the lookup by name cost ~600 instructions a call.
    /// The iterator methods SPL calls are kept by the class
    /// ([`Class::named_method`]: an outer and an inner iterator call more
    /// of them than a few shared entries hold), other names in
    /// [`Vm::method_name_cache`]. A name the class has no method for goes
    /// the usual way (`__call`) every time.
    pub fn call_method_by_name(
        &mut self,
        o: &Obj,
        name: &str,
        args: Vec<Value>,
    ) -> VmResult<Value> {
        let cls = crate::object::class_of(o);
        if let Some(m) = cls.named_method(name) {
            if let Some(v) = self.quick_answer(o, m, &args) {
                return Ok(v);
            }
            let m = m.clone();
            return Ok(self.call_method(o, &m, args)?.deref());
        }
        let hit = self.method_name_cache.iter().find_map(|(c, n, m)| {
            (std::ptr::eq(c.as_ptr(), Rc::as_ptr(cls)) && &**n == name)
                .then(|| m.upgrade())
                .flatten()
        });
        if let Some(m) = hit {
            if let Some(v) = self.quick_answer(o, &m, &args) {
                return Ok(v);
            }
            return Ok(self.call_method(o, &m, args)?.deref());
        }
        if let Some(m) = crate::call::class_method_lc(cls, name) {
            let entry = (Rc::downgrade(cls), Box::from(name), Rc::downgrade(&m));
            let slot = self.method_name_cache_next % METHOD_NAME_CACHE;
            if let Some(e) = self.method_name_cache.get_mut(slot) {
                *e = entry;
            } else {
                self.method_name_cache.push(entry);
            }
            self.method_name_cache_next = self.method_name_cache_next.wrapping_add(1);
            return Ok(self.call_method(o, &m, args)?.deref());
        }
        self.call_method_name(o, name, args)
    }

    /// Reports `msg` while an exception is on its way (`EG(exception)`): no
    /// error handler sees it, and where one would, it is lost.
    pub fn raise_while_throwing(&mut self, level: i64, msg: &str) {
        // (What it gives is not looked at: the exception stays.)
        let _ = self.with_diagnostics_lost(|vm| vm.raise(level, msg));
    }

    /// [`Vm::call_method_by_name`] for a fetch that writes: the reference a
    /// method declared `function &name()` returns stays one.
    pub fn call_method_for_write(
        &mut self,
        o: &Obj,
        name: &str,
        args: Vec<Value>,
    ) -> VmResult<Value> {
        match crate::call::class_method_lc(crate::object::class_of(o), name) {
            Some(m) => self.call_method(o, &m, args),
            None => self.call_method_name(o, name, args),
        }
    }

    /// The native method `name` of `o` called without arguments from native
    /// code (`zend_call_known_instance_method_with_0_params`), its work done
    /// by `run`, which the caller knows to be what the handler does: `run`
    /// has the method's frame as `EG(current_execute_data)`, and what is due
    /// after a call is done after it. `None`, and `run` has not run, when
    /// the method is not such a one or an observer is to see the call.
    pub fn in_method_frame(
        &mut self,
        o: &Obj,
        name: &str,
        run: impl FnOnce(&mut Vm) -> VmResult<Value>,
    ) -> Option<VmResult<Value>> {
        let cls = crate::object::class_of(o);
        let m = cls.named_method(name)?;
        if self.observer.enabled || self.current_execute_data.is_null() || m.is_static() {
            return None;
        }
        let Func::Builtin(b) = &m.func else {
            return None;
        };
        if b.flags & (crate::func::flags::DEPRECATED | crate::func::flags::NODISCARD) != 0 {
            return None;
        }
        Some(crate::zend_execute::in_native_method(self, o, m, b, run))
    }

    /// What method `m` of `o` answers without a call of it: it is native,
    /// only needs the object's state ([`QuickMethodFn`], [`QuickCallFn`]),
    /// gets no argument, and nobody observes calls.
    #[inline]
    fn quick_answer(&self, o: &Obj, m: &crate::func::Method, args: &[Value]) -> Option<Value> {
        if !args.is_empty() || self.observer.enabled {
            return None;
        }
        if let Some(read) = m.quick() {
            return read(o);
        }
        m.quick_call()?(o, args)
    }

    /// `zend_call_method(NULL, ce, ...)`: calls method `name` of `class`
    /// without an object (`$this` is unset, even for an instance method)
    /// and with `class` as the called scope; `None` when there is no such
    /// method.
    pub fn call_class_method(
        &mut self,
        class: &Rc<Class>,
        name: &str,
        args: Vec<Value>,
    ) -> Option<VmResult<Value>> {
        let m = class.find_method(name.as_bytes())?.clone();
        let call = crate::vm::PendingCall {
            scope: Some(m.scope()),
            called: Some(class.clone()),
            args: args.into_iter().collect(),
            ..crate::vm::PendingCall::new(m.func.clone())
        };
        Some(self.call_pending(call))
    }

    /// The `dtor_obj` handler of `InternalIterator` objects created by
    /// [`Vm::new_internal_iterator`]: runs [`NativeIterator::dtor`] (for
    /// SAPIs or extensions that register their own `InternalIterator`).
    pub fn internal_iterator_destruct(&mut self, o: &Obj) -> VmResult<()> {
        crate::weakref::ii_destruct(self, o)
    }

    /// `zend_try_array_init()` on by-reference argument `n`: the variable
    /// is set to `null` before its old value is destroyed
    /// (`zval_ptr_safe_dtor`), so a destructor running then sees `null`;
    /// afterwards it holds an empty array. A typed reference is assigned
    /// the array directly (`zend_try_assign_typed_ref_arr`).
    ///
    /// # Errors
    /// An exception thrown by a destructor of the old value (the variable
    /// still ends up an empty array).
    pub fn try_array_init_arg(&mut self, a: &Args, n: usize) -> VmResult<()> {
        let Some(r) = a.reference_in_place(n) else {
            return Ok(());
        };
        if crate::typed_refs::has_type_sources(r) {
            a.set_ref(n, Value::Array(ZArray::new()));
            return Ok(());
        }
        // `zval_ptr_safe_dtor`: a possible root when it stays referenced.
        let old = r.replace(Value::Null);
        crate::gc::possible_root(&old);
        old.release();
        let destructed = self.run_released_destructors();
        r.set(Value::Array(ZArray::new()));
        destructed
    }

    /// `ZEND_TRY_ASSIGN_REF_*` on by-reference argument `n`: like
    /// [`Vm::try_array_init_arg`], the variable is set to `null` before
    /// its old value is destroyed (`zval_ptr_safe_dtor`), so a destructor
    /// running then sees `null` (GH-17442); afterwards it holds `v`. A
    /// typed reference is assigned through [`Args::set_ref`].
    ///
    /// # Errors
    /// An exception thrown by a destructor of the old value (the variable
    /// still ends up holding `v`).
    pub fn try_assign_ref_arg(&mut self, a: &Args, n: usize, v: Value) -> VmResult<()> {
        let Some(r) = a.reference_in_place(n) else {
            return Ok(());
        };
        if crate::typed_refs::has_type_sources(r) {
            a.set_ref(n, v);
            return Ok(());
        }
        // `zval_ptr_safe_dtor`: a possible root when it stays referenced.
        let old = r.replace(Value::Null);
        crate::gc::possible_root(&old);
        old.release();
        let destructed = self.run_released_destructors();
        r.set(v);
        destructed
    }

    /// Calls a callable resolved by [`Vm::resolve_callable`] with
    /// positional arguments (`zend_call_function` with a cached
    /// `zend_fcall_info_cache`).
    ///
    /// # Errors
    /// Whatever the callee throws.
    pub fn call_resolved(
        &mut self,
        call: crate::vm::PendingCall,
        args: Vec<Value>,
    ) -> VmResult<Value> {
        self.call_resolved_named(call, args, Vec::new())
    }

    /// Creates an instance of a class (without calling the constructor).
    pub fn new_object(&mut self, class: &Rc<Class>) -> VmResult<Obj> {
        self.instantiate_unchecked(class)
    }

    /// Creates an instance and calls its constructor with `args`.
    pub fn new_object_with_args(&mut self, class: &Rc<Class>, args: Vec<Value>) -> VmResult<Obj> {
        let o = self.instantiate(class)?;
        if let Some(m) = &class.magic.construct {
            self.call_method(&o, m, args)?;
        }
        Ok(o)
    }

    /// Reads a property (with visibility of the current scope and magic).
    pub fn get_property(&mut self, o: &Obj, name: &str) -> VmResult<Value> {
        self.read_property(o, &ZStr::from(name), crate::opcode::FetchMode::Read)
    }

    /// Writes a property.
    pub fn set_property(&mut self, o: &Obj, name: &str, v: Value) -> VmResult<()> {
        self.write_property(o, &ZStr::from(name), v).map(|_| ())
    }

    /// Writes a property as code in class `scope` would (private/protected
    /// access, readonly initialization scope), e.g. PDO's fetch-into-class.
    pub fn set_property_scoped(
        &mut self,
        o: &Obj,
        name: &str,
        v: Value,
        scope: &Rc<Class>,
    ) -> VmResult<()> {
        self.update_property(o, &ZStr::from(name), v, Some(scope))
    }

    /// `zend_update_property_ex(scope, ...)`: writes a property whose name
    /// is a string already as code in class `scope` would; without one, as
    /// the running code.
    pub fn update_property(
        &mut self,
        o: &Obj,
        name: &ZStr,
        v: Value,
        scope: Option<&Rc<Class>>,
    ) -> VmResult<()> {
        // (The value the write leaves is nobody's: it is not asked for.)
        let write = |vm: &mut Vm| vm.write_property_assign(o, name, v, false).map(|_| ());
        let Some(scope) = scope else {
            return write(self);
        };
        // `EG(fake_scope)` while code on C's ops runs.
        let write = match self.with_zend_fake_scope(Some(scope.clone()), write) {
            Ok(r) => return r,
            Err(w) => w,
        };
        let idx = self
            .frames
            .iter()
            .rposition(|f| f.kind() != crate::vm::FrameKind::Builtin);
        let Some(idx) = idx else {
            return write(self);
        };
        let saved = self.frames[idx].scope_mut().replace(scope.clone());
        let r = write(self);
        if let Some(f) = self.frames.get_mut(idx) {
            *f.scope_mut() = saved;
        }
        r
    }

    /// Instantiates `class` and calls its constructor with positional and
    /// named arguments (`new C(...$args, name: $v)`).
    pub fn new_object_named(
        &mut self,
        class: &Rc<Class>,
        args: Vec<Value>,
        named: Vec<(ZStr, Value)>,
    ) -> VmResult<Obj> {
        self.construct_with(class, args, named)
    }

    /// Calls a method with positional and named arguments.
    pub fn call_method_named(
        &mut self,
        o: &Obj,
        method: &str,
        args: Vec<Value>,
        named: Vec<(ZStr, Value)>,
    ) -> VmResult<Value> {
        let cb = Value::Array(php_runtime::ZArray::from_values([
            Value::Object(o.clone()),
            Value::Str(ZStr::from(method)),
        ]));
        self.call_value_named(&cb, args, named)
    }

    /// Validates an incoming reference for native property-table writeback,
    /// attaching the declared slot type source without changing storage.
    /// `key` is the exact table key (mangled for nonpublic properties), not
    /// a userland property name; this does not perform a property setter.
    /// Store the same reference immediately on the returned lazy target,
    /// before using it: a type source is live only while its slot holds it.
    /// Dynamic keys, including numeric ones, do not acquire a type source.
    pub fn prepare_property_table_reference(
        &mut self,
        o: &Obj,
        key: &ArrayKey,
        r: &PhpRef,
    ) -> VmResult<Obj> {
        let target = self.lazy_object_for(o)?;
        let cls = crate::object::class_of(&target).clone();
        if let Some(pi) = cls.props.iter().find(|pi| {
            !pi.is_virtual() && pi.flags & flags::STATIC == 0 && crate::props::mangle(pi) == *key
        }) {
            if pi.is_readonly() {
                return Err(self.make_throw(
                    "Error",
                    &format!(
                        "Cannot acquire reference to readonly property {}::${}",
                        pi.class, pi.name
                    ),
                ));
            }
            self.bind_slot_ref(&target, pi.slot as usize, &Value::Reference(r.clone()))?;
        }
        Ok(target)
    }

    /// Gives a new object of a class without properties of its own the
    /// elements of `t` as its properties, the table itself when its keys
    /// are all strings (`Z_OBJ_P(o)->properties =
    /// zend_symtable_to_proptable(t)`).
    pub fn set_property_table(&mut self, o: &Obj, t: &ZArray) {
        *crate::object::data(o).dynamic.borrow_mut() = Some(t.symtable_to_proptable());
    }

    /// Writes a declared or dynamic property directly (no visibility,
    /// readonly or type checks) — for initializing native objects.
    pub fn set_property_raw(&mut self, o: &Obj, name: &str, v: Value) {
        let n = ZStr::from(name);
        let cls = crate::object::class_of(o).clone();
        if let Some(pi) = cls.props.iter().rev().find(|p| p.name == n) {
            crate::object::data(o).slots.borrow_mut()[pi.slot as usize] = v;
            return;
        }
        self.write_dynamic_prop(o, n, v);
    }

    /// An INI value as a string (`None` if unknown).
    pub fn ini_string(&self, name: &str) -> Option<Vec<u8>> {
        self.ini.ini_get(name)
    }

    /// An INI value as an integer.
    pub fn ini_long(&self, name: &str) -> i64 {
        self.ini.get_long(name)
    }

    /// `zend.max_allowed_stack_size` and `zend.reserved_stack_size`, as
    /// [`Vm::ini_long`] reads them. Both are `INI_SYSTEM`, so they are
    /// read once: an extension that checks its native recursion on every
    /// call (SPL's methods) paid two lookups by name each time.
    pub fn stack_size_inis(&self) -> (i64, i64) {
        if let Some(t) = self.stack_size_inis.get() {
            return t;
        }
        let t = (
            self.ini.get_long("zend.max_allowed_stack_size"),
            self.ini.get_long("zend.reserved_stack_size"),
        );
        self.stack_size_inis.set(Some(t));
        t
    }

    /// An INI value as a boolean.
    pub fn ini_bool(&self, name: &str) -> bool {
        self.ini.get_bool(name)
    }

    /// Writes output (through output buffering).
    pub fn output(&mut self, data: &[u8]) {
        self.echo(data);
    }

    /// Registers a builtin function at runtime (same as
    /// [`ModuleBuilder::function`]).
    pub fn register_function(&mut self, signature: &str, handler: NativeFn) {
        crate::builtins::reg_dynamic(self, signature, handler);
    }

    /// Registers a builtin function from a static stub signature borrowing `&'static str`.
    pub fn register_function_static(&mut self, signature: &'static str, handler: NativeFn) {
        crate::builtins::reg(self, signature, handler);
    }

    /// The currently registered function `name`, if native.
    pub fn native_function(&self, name: &str) -> Option<Rc<Builtin>> {
        match self.functions.get(name.to_ascii_lowercase().as_bytes()) {
            Some(Func::Builtin(b)) => Some(b.clone()),
            _ => None,
        }
    }
}

impl Args {
    /// String argument `n` (declared `string`; already coerced).
    #[inline]
    pub fn str(&self, n: usize) -> ZStr {
        match self.values.get(n).map(Value::kind) {
            Some(Kind::Str(s)) => s.clone(),
            _ => crate::builtins::util::s(self, n),
        }
    }

    /// String argument `n` borrowed in place when it is a string value
    /// (`Z_PARAM_STR`: the handler reads the argument's `zend_string`
    /// without taking a reference), else [`Args::str`]'s owned string.
    #[inline]
    pub fn zstr(&self, n: usize) -> std::borrow::Cow<'_, ZStr> {
        match self.values.get(n).map(Value::kind) {
            Some(Kind::Str(s)) => std::borrow::Cow::Borrowed(s),
            _ => std::borrow::Cow::Owned(crate::builtins::util::s(self, n)),
        }
    }

    /// Optional nullable integer argument `n` (`Z_PARAM_LONG_OR_NULL`
    /// after `Z_PARAM_OPTIONAL`): `None` when it was not passed or is
    /// `null`, else [`Args::int`] — without copying the value.
    #[inline]
    pub fn opt_int(&self, n: usize) -> Option<i64> {
        if !self.has(n) {
            return None;
        }
        match self.values.get(n).map(Value::kind) {
            Some(Kind::Int(i)) => Some(*i),
            Some(Kind::Undef | Kind::Null) | None => None,
            Some(_) => self.opt(n).map(|_| self.int(n)),
        }
    }

    /// Borrowed string bytes of argument `n` if it is a string without reference.
    #[inline]
    pub fn str_bytes(&self, n: usize) -> Option<&[u8]> {
        crate::builtins::util::str_bytes(self, n)
    }

    /// Integer argument `n` (declared `int`).
    #[inline]
    pub fn int(&self, n: usize) -> i64 {
        match self.values.get(n).map(Value::kind) {
            Some(Kind::Int(i)) => *i,
            _ => crate::builtins::util::i(self, n),
        }
    }

    /// Float argument `n` (declared `float`).
    #[inline]
    pub fn float(&self, n: usize) -> f64 {
        match self.values.get(n).map(Value::kind) {
            Some(Kind::Float(f)) => *f,
            _ => crate::builtins::util::f(self, n),
        }
    }

    /// Bool argument `n` (declared `bool`): a direct type tag check
    /// (`Z_PARAM_BOOL`'s fast path) before the general helper.
    #[inline]
    pub fn bool(&self, n: usize) -> bool {
        match self.values.get(n).map(Value::kind) {
            Some(Kind::Bool(b)) => *b,
            _ => crate::builtins::util::b(self, n),
        }
    }

    /// Array argument `n` (declared `array`).
    #[inline]
    pub fn array(&self, n: usize) -> ZArray {
        crate::builtins::util::arr(self, n)
    }

    /// Array argument `n` (declared `array`) borrowed in place when it is
    /// an array value (`Z_PARAM_ARRAY_HT`: the handler reads the
    /// argument's table without taking a reference), else
    /// [`Args::array`]'s owned array.
    #[inline]
    pub fn array_ref(&self, n: usize) -> std::borrow::Cow<'_, ZArray> {
        match self.values.get(n).map(Value::kind) {
            Some(Kind::Array(x)) => std::borrow::Cow::Borrowed(x),
            _ => std::borrow::Cow::Owned(crate::builtins::util::arr(self, n)),
        }
    }

    /// Argument `n` borrowed in place (`Z_PARAM_ZVAL`), or a PHP
    /// reference's current value copied out, `Null` if missing: what
    /// [`Args::at`] returns, without copying a plain value.
    #[inline]
    pub fn at_ref(&self, n: usize) -> std::borrow::Cow<'_, Value> {
        match self.values.get(n).map(|v| (v, v.kind())) {
            Some((_, Kind::Reference(r))) => std::borrow::Cow::Owned(r.get()),
            Some((v, _)) => std::borrow::Cow::Borrowed(v),
            None => std::borrow::Cow::Owned(Value::Null),
        }
    }

    /// Argument `n` if it was passed and is not `null`.
    #[inline]
    pub fn opt(&self, n: usize) -> Option<Value> {
        crate::builtins::util::opt(self, n)
    }

    /// [`Args::opt`] without copying a plain value: argument `n` borrowed
    /// in place, or a PHP reference's current value copied out; `None`
    /// when it was not passed or is `null`.
    #[inline]
    pub fn opt_ref(&self, n: usize) -> Option<std::borrow::Cow<'_, Value>> {
        if !self.has(n) {
            return None;
        }
        match self.values.get(n).map(|v| (v, v.kind())) {
            Some((_, Kind::Undef | Kind::Null)) | None => None,
            Some((_, Kind::Reference(r))) => {
                let v = r.get();
                (!v.is_null()).then_some(std::borrow::Cow::Owned(v))
            }
            Some((v, _)) => Some(std::borrow::Cow::Borrowed(v)),
        }
    }

    /// Throws `ValueError("func(): Argument #n ($name) msg")`
    /// (`zend_argument_value_error`); `n` is 1-based.
    #[cold]
    pub fn value_error(&self, vm: &mut Vm, n: usize, msg: &str) -> Throw {
        crate::builtins::util::value_error(vm, self, n, msg)
    }

    /// Throws `TypeError("func(): Argument #n ($name) msg")`
    /// (`zend_argument_type_error`); `n` is 1-based.
    #[cold]
    pub fn type_error(&self, vm: &mut Vm, n: usize, msg: &str) -> Throw {
        crate::builtins::util::type_error(vm, self, n, msg)
    }
}

/// Reports an exception from a `properties_for` hook that still returns
/// its table, like a php-src `get_debug_info` handler leaving the
/// exception in `EG(exception)` (`dom_get_debug_info` on an unconstructed
/// `DOMXPath`, `XMLReader` property reads before `read()`):
/// `var_dump()`/`print_r()`/`debug_zval_dump()` print the whole dump,
/// then throw it. The first exception of a dump wins.
pub fn defer_handler_throw(t: Throw) {
    crate::builtins::dump::defer_throw(t);
}

/// Parses a stub signature (exposed for tests of extensions).
pub fn check_signature(sig: &str) -> (String, usize) {
    let s = parse_sig_borrowed(sig);
    let _ = flags::PUBLIC;
    (s.name.to_string(), s.params.len())
}

/// Parses a stub signature borrowing the name from `sig` without intermediate allocations.
pub fn check_signature_borrowed(sig: &str) -> (&str, usize) {
    let s = parse_sig_borrowed(sig);
    let _ = flags::PUBLIC;
    (s.name, s.params.len())
}

/// The entries of [`Vm::method_name_cache`].
const METHOD_NAME_CACHE: usize = 4;

#[cfg(test)]
mod tests {
    use super::{Args, ClassHooks, Extension, ModuleBuilder, VmResult};
    use crate::func::Method;
    use crate::{Vm, VmOptions};
    use php_runtime::{Obj, Value, ZStr};
    use std::cell::RefCell;
    use std::io::Write;
    use std::rc::Rc;

    #[derive(Clone, Default)]
    struct Sink(Rc<RefCell<Vec<u8>>>);

    impl Write for Sink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.borrow_mut().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn answer(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
        Ok(Value::Int(a.int(0) + i64::from(a.has(0))))
    }

    fn hidden(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
        Ok(Value::Int(a.int(0) * 10))
    }

    /// A `get_method` that serves `hidden()` outside the method table.
    fn driver_method(vm: &mut Vm, _o: &Obj, name: &ZStr) -> Option<Rc<Method>> {
        if !name.eq_ignore_ascii_case(b"hidden") {
            return None;
        }
        let cls = vm.find_class(b"Driver")?;
        Some(super::native_method(
            &cls,
            "hidden(int $x): int",
            crate::func::flags::PUBLIC,
            hidden,
        ))
    }

    struct TestExt;

    impl Extension for TestExt {
        fn name(&self) -> &'static str {
            "testext"
        }
        fn register(&self, m: &mut ModuleBuilder<'_>) {
            m.function_static("old_fn(int $x = 41): int", answer)
                .deprecated("8.4", "use new_fn()");
            m.constant_deprecated("OLD_CONST", Value::Int(7), "", "gone soon");
            let vm = m.vm();
            crate::ext::ClassBuilder::new("Suit")
                .backed_enum("string")
                .case("Hearts", Some(Value::Str("H".into())))
                .case("Spades", Some(Value::Str("S".into())))
                .deprecated_constant("OLD", Value::Int(1), "", "")
                .register(vm);
            crate::ext::ClassBuilder::new("Unit")
                .unit_enum()
                .case("A", None)
                .register(vm);
            crate::ext::ClassBuilder::new("Driver")
                .hooks(ClassHooks {
                    extra_method: Some(driver_method),
                    ..Default::default()
                })
                .register(vm);
        }
    }

    fn run(src: &str) -> String {
        let sink = Sink::default();
        let mut vm =
            Vm::with_extensions(&VmOptions::default(), Box::new(sink.clone()), &[&TestExt]);
        vm.run_script(src.as_bytes(), "test.php");
        drop(vm);
        let out = sink.0.borrow().clone();
        String::from_utf8_lossy(&out).into_owned()
    }

    /// `ClassHooks::extra_method` (`dbh_method_get`): a method outside the
    /// class table is callable and exists for objects, but not for the
    /// class name or `get_class_methods()`, and a `__call` hides it.
    #[test]
    fn extra_methods_outside_the_class_table() {
        let out = run(
            "<?php $d = new Driver; echo $d->hidden(2), method_exists($d, 'hidden') ? 'y' : 'n',\n\
             method_exists('Driver', 'hidden') ? 'y' : 'n', is_callable([$d, 'HIDDEN']) ? 'y' : 'n',\n\
             get_class_methods($d) === [] ? 'e' : 'n', call_user_func([$d, 'hidden'], 3);\n\
             class Sub extends Driver { function __call($n, $a) { return 'magic'; } }\n\
             echo (new Sub)->hidden(1), method_exists(new Sub, 'hidden') ? 'y' : 'n';",
        );
        assert_eq!(out, "20ynye30magicn");
    }

    #[test]
    fn native_enums() {
        let out = run(
            "<?php var_dump(Suit::from('S'), Suit::tryFrom('x'), Suit::Hearts->value, Suit::cases()[1]->name,\n\
             Unit::A instanceof UnitEnum, Suit::Hearts instanceof BackedEnum, Unit::A->name);",
        );
        assert_eq!(
            out,
            "enum(Suit::Spades)\nNULL\nstring(1) \"H\"\nstring(6) \"Spades\"\nbool(true)\nbool(true)\nstring(1) \"A\"\n"
        );
    }

    #[test]
    fn deprecations() {
        let out = run("<?php echo old_fn(), \"\\n\", OLD_CONST, \"\\n\", Suit::OLD, \"\\n\";");
        assert_eq!(
            out,
            "\nDeprecated: Function old_fn() is deprecated since 8.4, use new_fn() in test.php on line 1\n41\n\
             \nDeprecated: Constant OLD_CONST is deprecated, gone soon in test.php on line 1\n7\n\
             \nDeprecated: Constant Suit::OLD is deprecated in test.php on line 1\n1\n"
        );
    }
}
