// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! `ext/tokenizer` for the FerricPHP VM: `token_get_all()`, `token_name()`,
//! the `PhpToken` class and the `T_*` constants, on top of `php-lexer`
//! (tokens) and `php-parser` (`TOKEN_PARSE` mode).
//!
//! Ref: `ext/tokenizer/tokenizer.c`.

#![forbid(unsafe_code)]

pub mod feedback;

use php_lexer::{LexMode, LexWarning, Lexer, LexerOptions, TokenKind};
use php_parser::ast::DiagnosticLevel;
use php_parser::{ErrorKind, ParseOptions};
use php_runtime::{HashTable, Obj, Owned, Value, ZArray, ZStr};
use php_vm::class::{cflags, Class, InternalKind};
use php_vm::ext::{acc, Args, Extension, ModuleBuilder, Throw, VmResult};
use php_vm::Vm;
use std::rc::Rc;

/// The `TOKEN_PARSE` flag of `token_get_all()` / `PhpToken::tokenize()`.
pub const TOKEN_PARSE: i64 = 1;

/// `E_DEPRECATED` etc., the levels of parser diagnostics.
const E_WARNING: i64 = 2;
const E_COMPILE_WARNING: i64 = 128;
const E_DEPRECATED: i64 = 8192;

/// The `tokenizer` extension.
#[derive(Debug, Clone, Copy, Default)]
pub struct Tokenizer;

/// `get_token_type_name()`: the `T_*` name of a token id, `None` for
/// character tokens and unknown ids.
#[must_use]
pub fn token_type_name(id: i64) -> Option<&'static str> {
    TokenKind::from_id(id)
        .filter(|&k| k != TokenKind::Error)
        .and_then(TokenKind::name)
}

fn lexer_options(vm: &Vm) -> LexerOptions {
    LexerOptions {
        short_tags: vm.ini_bool("short_open_tag"),
        ..LexerOptions::default()
    }
}

/// Conservative initial packed capacity for token arrays: avoids repeated
/// early growths on typical PHP scripts while capping upfront allocation so
/// huge inline-HTML files never blow `memory_limit`.
#[inline]
fn estimate_token_capacity(src_len: usize) -> usize {
    if src_len == 0 {
        0
    } else {
        (src_len / 8).clamp(8, 256)
    }
}

/// Runs `TOKEN_PARSE` syntax validation and collects the sorted byte offsets
/// of keywords accepted as identifiers by the parser (`zend_lex_tstring()`).
/// Returns `Ok(None)` when `TOKEN_PARSE` is not set.
fn parse_for_token_parse(
    vm: &mut Vm,
    src: &[u8],
    opts: LexerOptions,
    flags: i64,
) -> VmResult<Option<Vec<usize>>> {
    if flags & TOKEN_PARSE == 0 {
        return Ok(None);
    }
    let parse_opts = ParseOptions {
        short_open_tag: opts.short_tags,
        syntax_only: true,
        record_identifier_tokens: true,
        ..ParseOptions::default()
    };
    let parsed = php_parser::parse(src, &parse_opts);
    let warnings = match &parsed {
        Ok(p) => &p.warnings,
        Err(e) => &e.warnings,
    };
    let empty = ZStr::empty();
    for w in warnings {
        let level = match w.level {
            DiagnosticLevel::CompileWarning => E_COMPILE_WARNING,
            DiagnosticLevel::Deprecated => E_DEPRECATED,
            DiagnosticLevel::Warning => E_WARNING,
        };
        vm.error_at(level, &w.message, &empty, w.line)?;
    }
    match parsed {
        Ok(p) => Ok(Some(p.identifier_tokens)),
        Err(e) => {
            let class = match e.kind {
                ErrorKind::Parse => "ParseError",
                ErrorKind::Compile => "CompileError",
            };
            Err(throw_at(vm, class, &e.message, i64::from(e.line)))
        }
    }
}

/// Streams tokens of `src` directly into `emit(id, text, line, pos)` in one
/// pass without intermediate `Vec<TokenInfo>` / `Vec<Tok>` copies, applying
/// `__halt_compiler` tail handling (including GH-25936's pending newline
/// increment after `__halt_compiler()?>\n`) and any `TOKEN_PARSE`
/// identifier-offset reclassifications (`ident_offsets`, sorted ascending).
///
/// # Observability invariant
///
/// - Token ids, texts, line numbers and byte offsets match `token_get_all()`
///   and `PhpToken::tokenize()` in php-src master byte-for-byte.
/// - `ident_offsets` comes from `php_parser::parse` on the exact same `src`
///   slice with identical `short_open_tag`, `start_in_scripting: false`,
///   `skip_shebang: false`, and `multibyte: false`, so recorded byte offsets
///   match the tokenizer lexer's `tok.span.lo()` in strictly ascending order.
fn stream_tokens<'a, F>(
    src: &'a [u8],
    opts: LexerOptions,
    ident_offsets: Option<&[usize]>,
    mut emit: F,
) -> VmResult<Vec<LexWarning>>
where
    F: FnMut(i64, &'a [u8], u32, usize) -> VmResult<()>,
{
    let mut lexer = Lexer::with_options(
        src,
        LexerOptions {
            mode: LexMode::Tokenizer,
            ..opts
        },
    );
    let offsets = ident_offsets.unwrap_or(&[]);
    let mut ident_idx = 0usize;
    let mut need_tokens: Option<u32> = None;
    while let Some(tok) = lexer.next_token() {
        let pos = tok.span.lo();
        let text = tok.text(src);
        let line = tok.span.line;
        let id = if offsets.is_empty() {
            tok.kind.id()
        } else {
            while ident_idx < offsets.len() && offsets[ident_idx] < pos {
                ident_idx += 1;
            }
            if ident_idx < offsets.len() && offsets[ident_idx] == pos {
                ident_idx += 1;
                TokenKind::String.id()
            } else {
                tok.kind.id()
            }
        };
        emit(id, text, line, pos)?;
        if let Some(n) = need_tokens.as_mut() {
            if !tok.kind.is_trivia() {
                *n -= 1;
                if *n == 0 {
                    let rest = lexer.offset();
                    if rest < src.len() {
                        // GH-25936: when the 3rd non-trivia token following
                        // `T_HALT_COMPILER` is a closing tag that consumed a
                        // trailing newline, the trailing `T_INLINE_HTML` data
                        // starts on the next line.
                        let tail_line = if tok.kind == TokenKind::CloseTag
                            && matches!(text.last(), Some(b'\n' | b'\r'))
                        {
                            line + 1
                        } else {
                            line
                        };
                        emit(TokenKind::InlineHtml.id(), &src[rest..], tail_line, rest)?;
                    }
                    break;
                }
            }
        } else if tok.kind == TokenKind::HaltCompiler {
            need_tokens = Some(3);
        }
    }
    Ok(lexer.take_warnings())
}

/// Raises the scanner's warnings (an octal escape above `\377`) at the
/// running call, as C's scanner does while no file is being compiled. With
/// `TOKEN_PARSE` the parser has raised them already, at their own lines.
fn raise_scan_warnings(vm: &mut Vm, parsed: bool, warnings: &[LexWarning]) -> VmResult<()> {
    if !parsed {
        for w in warnings {
            vm.raise(E_COMPILE_WARNING, &w.message)?;
        }
    }
    Ok(())
}

/// Throws `class` with `message`, located in the tokenized code (file `""`,
/// the error line), as PHP does while compiling a string.
fn throw_at(vm: &mut Vm, class: &str, message: &str, line: i64) -> Throw {
    let Ok(Some(cls)) = vm.lookup_class(&ZStr::from(class)) else {
        return vm.throw(class, message);
    };
    match vm.new_object_with_args(&cls, vec![Value::Str(ZStr::from(message))]) {
        Ok(o) => {
            vm.set_property_raw(&o, "file", Value::Str(ZStr::empty()));
            vm.set_property_raw(&o, "line", Value::Int(line));
            Throw::Exception(o)
        }
        Err(t) => t,
    }
}

/// Builds a token text `Value`, returning static interned `ZStr`s for 0-byte
/// (`ZSTR_EMPTY_ALLOC`) and 1-byte (`ZSTR_CHAR`) tokens to match C PHP's
/// `make_str()` (`ext/tokenizer/tokenizer.c`) including `debug_zval_dump()`.
#[inline]
fn str_value(text: &[u8]) -> Value {
    let s = match text {
        [] => ZStr::empty(),
        [c] => ZStr::from_byte(*c),
        _ => ZStr::from(text),
    };
    Value::Str(s)
}

/// `token_get_all(string $code, int $flags = 0): array`
fn token_get_all(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let code = a.str(0);
    let src = code.as_bytes();
    let opts = lexer_options(vm);
    let ident_offsets = parse_for_token_parse(vm, src, opts, a.int(1))?;
    let mut out = HashTable::with_capacity_packed(estimate_token_capacity(src.len()));
    let warnings = stream_tokens(
        src,
        opts,
        ident_offsets.as_deref(),
        |id, text, line, _pos| {
            let elem = if id < 256 {
                str_value(text)
            } else {
                Value::Array(ZArray::from_list_sized(
                    3,
                    [Value::Int(id), str_value(text), Value::Int(i64::from(line))],
                ))
            };
            let _ = out.push(elem);
            Ok(())
        },
    )?;
    raise_scan_warnings(vm, ident_offsets.is_some(), &warnings)?;
    Ok(Value::Array(ZArray::from_table(out)))
}

/// `token_name(int $id): string`
#[allow(clippy::unnecessary_wraps)] // `NativeFn` signature
fn token_name(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let name = token_type_name(a.int(0)).unwrap_or("UNKNOWN");
    Ok(Value::Str(ZStr::from(name)))
}

/// Slot numbers of the `PhpToken` properties (`OBJ_PROP_NUM`).
const SLOT_ID: usize = 0;
const SLOT_TEXT: usize = 1;
const SLOT_LINE: usize = 2;
const SLOT_POS: usize = 3;

/// Names of `PhpToken`'s four backing slots in slot order.
const TOKEN_PROP_NAMES: [&[u8]; 4] = [b"id", b"text", b"line", b"pos"];

/// Default (uninitialized) values for the 4 backing slots of plain `PhpToken`.
const UNDEF_4: [Value; 4] = [Value::UNDEF, Value::UNDEF, Value::UNDEF, Value::UNDEF];

/// Whether `cls` keeps `PhpToken`'s unmodified backing slots `0..4` (`id`,
/// `text`, `line`, `pos`), with no native create hooks/state, no property
/// hooks, and no redeclared or shadowed overrides on those four properties.
///
/// # Observability invariant
///
/// Direct instantiation via `new_object_from_defaults_fast` + writing slots
/// `0..4` is indistinguishable from `vm.new_object` + 4× `set_property_raw`
/// whenever:
/// - `cls` is a concrete non-readonly class with `cls.hooks.is_none()`,
///   `cls.internal == InternalKind::None`, and no `NATIVE_STATE` tail room;
/// - `cls.props[0..4]` are the inherited `PhpToken` backing properties `id`,
///   `text`, `line`, `pos` at slots `0..4` (unhooked, non-virtual,
///   non-readonly, no default override) and no later slot shadows those names;
/// - for subclasses with extra properties/constants/statics, `cls.defaults`
///   is evaluated through `vm.new_object` (throwing on undefined constants as
///   C's `zend_update_class_constants` does), and `all_plain` is only `true`
///   when every default in `cls.defaults` satisfies `!Value::is_refcounted()`.
fn has_direct_token_slots(cls: &Class) -> bool {
    const DISALLOWED: u32 = cflags::ABSTRACT
        | cflags::INTERFACE
        | cflags::TRAIT
        | cflags::ENUM
        | cflags::NO_NEW
        | cflags::READONLY
        | cflags::NATIVE_STATE;
    if cls.flags & DISALLOWED != 0
        || cls.hooks.is_some()
        || cls.internal != InternalKind::None
        || cls.props.len() < 4
    {
        return false;
    }
    for (slot, expected) in TOKEN_PROP_NAMES.iter().enumerate() {
        let pi = &cls.props[slot];
        if pi.name.as_bytes() != *expected
            || pi.slot as usize != slot
            || pi.class.as_bytes() != b"PhpToken"
            || pi.default.is_some()
            || pi.is_virtual()
            || pi.is_readonly()
            || pi.hooks.is_some()
        {
            return false;
        }
    }
    // `set_property_raw` matches the last property with that name (`rev()`).
    for pi in &cls.props[4..] {
        if TOKEN_PROP_NAMES.contains(&pi.name.as_bytes()) {
            return false;
        }
    }
    true
}

/// Whether `cls` is unmodified `PhpToken` itself (exactly 4 `UNDEF` slots and
/// no constants or static properties to evaluate).
fn is_plain_php_token(cls: &Class) -> bool {
    cls.lc_name.as_bytes() == b"phptoken"
        && cls.props.len() == 4
        && cls.consts.is_empty()
        && cls.static_props.is_empty()
        && has_direct_token_slots(cls)
}

#[inline]
fn write_token_slots(o: &Obj, id: i64, text: &[u8], line: u32, pos: usize) {
    let mut slots = php_vm::object::data(o).slots.borrow_mut();
    slots[SLOT_ID] = Value::Int(id);
    slots[SLOT_TEXT] = str_value(text);
    slots[SLOT_LINE] = Value::Int(i64::from(line));
    slots[SLOT_POS] = Value::Int(i64::try_from(pos).unwrap_or(i64::MAX));
}

/// Reads property slot `slot` of a token, throwing PHP's "must not be
/// accessed before initialization" error when it is unset.
fn token_prop(vm: &mut Vm, o: &Obj, slot: usize, name: &str) -> VmResult<Value> {
    let v = php_vm::object::data(o)
        .slots
        .borrow()
        .get(slot)
        .cloned()
        .and_then(Value::into_opt);
    match v {
        Some(v) => Ok(v.deref()),
        None => Err(vm.throw(
            "Error",
            &format!("Typed property PhpToken::${name} must not be accessed before initialization"),
        )),
    }
}

fn token_id(vm: &mut Vm, o: &Obj) -> VmResult<i64> {
    match token_prop(vm, o, SLOT_ID, "id")?.into_owned() {
        Owned::Int(i) => Ok(i),
        _ => Ok(0),
    }
}

fn token_text(vm: &mut Vm, o: &Obj) -> VmResult<ZStr> {
    match token_prop(vm, o, SLOT_TEXT, "text")?.into_owned() {
        Owned::Str(s) => Ok(s),
        _ => Ok(ZStr::empty()),
    }
}

/// Fast path for a `PhpToken` subclass with unmodified slots `0..4` and extra
/// properties/constants/statics.
fn tokenize_direct_subclass(
    vm: &mut Vm,
    cls: &Rc<Class>,
    src: &[u8],
    opts: LexerOptions,
    ident_offsets: Option<&[usize]>,
    out: &mut HashTable,
) -> VmResult<Vec<LexWarning>> {
    {
        let guard = cls.extra().map(|x| x.defaults.borrow());
        if let Some(defaults) = guard.as_ref().and_then(|d| d.as_deref()) {
            let all_plain = defaults.iter().all(|v| !v.is_refcounted());
            return stream_tokens(src, opts, ident_offsets, |id, text, line, pos| {
                let o = php_vm::object::new_object_from_defaults_fast(
                    Rc::clone(cls),
                    defaults,
                    all_plain,
                );
                write_token_slots(&o, id, text, line, pos);
                let _ = out.push(Value::Object(o));
                Ok(())
            });
        }
    }
    let mut cached_all_plain: Option<bool> = None;
    stream_tokens(src, opts, ident_offsets, |id, text, line, pos| {
        let o = if let Some(all_plain) = cached_all_plain {
            let guard = cls.extra().map(|x| x.defaults.borrow());
            if let Some(defaults) = guard.as_ref().and_then(|d| d.as_deref()) {
                php_vm::object::new_object_from_defaults_fast(Rc::clone(cls), defaults, all_plain)
            } else {
                drop(guard);
                vm.new_object(cls)?
            }
        } else {
            let o = vm.new_object(cls)?;
            cached_all_plain = cls.extra().and_then(|x| {
                let defaults = x.defaults.borrow();
                Some(defaults.as_deref()?.iter().all(|v| !v.is_refcounted()))
            });
            o
        };
        write_token_slots(&o, id, text, line, pos);
        let _ = out.push(Value::Object(o));
        Ok(())
    })
}

/// `PhpToken::tokenize(string $code, int $flags = 0): static[]`
fn tokenize(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let cls: Rc<Class> = match a.called.clone() {
        Some(c) => c,
        None => match vm.lookup_class(&ZStr::from("PhpToken"))? {
            Some(c) => c,
            None => return Err(vm.throw("Error", "Class \"PhpToken\" not found")),
        },
    };
    if cls.flags & cflags::ABSTRACT != 0 {
        return Err(vm.throw(
            "Error",
            &format!("Cannot instantiate abstract class {}", cls.name),
        ));
    }
    let code = a.str(0);
    let src = code.as_bytes();
    let opts = lexer_options(vm);
    let ident_offsets = parse_for_token_parse(vm, src, opts, a.int(1))?;
    let mut out = HashTable::with_capacity_packed(estimate_token_capacity(src.len()));

    let warnings = if is_plain_php_token(&cls) {
        stream_tokens(
            src,
            opts,
            ident_offsets.as_deref(),
            |id, text, line, pos| {
                let o =
                    php_vm::object::new_object_from_defaults_fast(Rc::clone(&cls), &UNDEF_4, true);
                write_token_slots(&o, id, text, line, pos);
                let _ = out.push(Value::Object(o));
                Ok(())
            },
        )?
    } else if has_direct_token_slots(&cls) {
        tokenize_direct_subclass(vm, &cls, src, opts, ident_offsets.as_deref(), &mut out)?
    } else {
        stream_tokens(
            src,
            opts,
            ident_offsets.as_deref(),
            |id, text, line, pos| {
                let o = vm.new_object(&cls)?;
                vm.set_property_raw(&o, "id", Value::Int(id));
                vm.set_property_raw(&o, "text", str_value(text));
                vm.set_property_raw(&o, "line", Value::Int(i64::from(line)));
                vm.set_property_raw(
                    &o,
                    "pos",
                    Value::Int(i64::try_from(pos).unwrap_or(i64::MAX)),
                );
                let _ = out.push(Value::Object(o));
                Ok(())
            },
        )?
    };
    raise_scan_warnings(vm, ident_offsets.is_some(), &warnings)?;
    Ok(Value::Array(ZArray::from_table(out)))
}

/// `PhpToken::__construct(int $id, string $text, int $line = -1, int $pos = -1)`
#[allow(clippy::unnecessary_wraps)] // `NativeFn` signature
fn construct(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let o = a.this_obj();
    if has_direct_token_slots(&php_vm::object::data(&o).class) {
        let mut slots = php_vm::object::data(&o).slots.borrow_mut();
        slots[SLOT_ID] = Value::Int(a.int(0));
        slots[SLOT_TEXT] = Value::Str(a.str(1));
        slots[SLOT_LINE] = Value::Int(a.int(2));
        slots[SLOT_POS] = Value::Int(a.int(3));
        return Ok(Value::Null);
    }
    vm.set_property_raw(&o, "id", Value::Int(a.int(0)));
    vm.set_property_raw(&o, "text", Value::Str(a.str(1)));
    vm.set_property_raw(&o, "line", Value::Int(a.int(2)));
    vm.set_property_raw(&o, "pos", Value::Int(a.int(3)));
    Ok(Value::Null)
}

/// `PhpToken::is($kind): bool`
fn is(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let o = a.this_obj();
    match a.at(0).into_owned() {
        Owned::Int(k) => Ok(Value::Bool(token_id(vm, &o)? == k)),
        Owned::Str(s) => Ok(Value::Bool(token_text(vm, &o)? == s)),
        Owned::Array(arr) => {
            let mut id = None;
            let mut text = None;
            for (_, entry) in &arr {
                match entry.deref().into_owned() {
                    Owned::Int(k) => {
                        let id = match id {
                            Some(i) => i,
                            None => *id.insert(token_id(vm, &o)?),
                        };
                        if id == k {
                            return Ok(Value::Bool(true));
                        }
                    }
                    Owned::Str(s) => {
                        if text.is_none() {
                            text = Some(token_text(vm, &o)?);
                        }
                        if text.as_ref() == Some(&s) {
                            return Ok(Value::Bool(true));
                        }
                    }
                    other => {
                        let msg = format!(
                            "must only have elements of type string|int, {} given",
                            Value::from(other).value_name()
                        );
                        return Err(a.type_error(vm, 1, &msg));
                    }
                }
            }
            Ok(Value::Bool(false))
        }
        other => {
            let msg = format!(
                "must be of type string|int|array, {} given",
                Value::from(other).value_name()
            );
            Err(a.type_error(vm, 1, &msg))
        }
    }
}

/// `PhpToken::isIgnorable(): bool`
fn is_ignorable(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let id = token_id(vm, &a.this_obj())?;
    let ignorable = TokenKind::from_id(id).is_some_and(TokenKind::is_trivia) && id >= 256;
    Ok(Value::Bool(ignorable))
}

/// `PhpToken::getTokenName(): ?string`
fn get_token_name(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let id = token_id(vm, &a.this_obj())?;
    if id < 256 {
        // `RETURN_CHAR`: the low byte of the id, interned (`ZSTR_CHAR`).
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let c = id as u8;
        return Ok(Value::Str(ZStr::from_byte(c)));
    }
    Ok(token_type_name(id).map_or(Value::Null, |n| Value::Str(ZStr::from(n))))
}

/// `PhpToken::__toString(): string`
fn to_string(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    Ok(Value::Str(token_text(vm, &a.this_obj())?))
}

impl Extension for Tokenizer {
    fn name(&self) -> &'static str {
        "tokenizer"
    }

    fn register(&self, m: &mut ModuleBuilder<'_>) {
        for &kind in TokenKind::ALL {
            if kind == TokenKind::Error {
                continue;
            }
            if let Some(name) = kind.name() {
                let name = if kind == TokenKind::PaamayimNekudotayim {
                    "T_PAAMAYIM_NEKUDOTAYIM"
                } else {
                    name
                };
                m.constant(name, Value::Int(kind.id()));
            }
        }
        m.constant(
            "T_DOUBLE_COLON",
            Value::Int(TokenKind::PaamayimNekudotayim.id()),
        );
        m.constant("TOKEN_PARSE", Value::Int(TOKEN_PARSE));
        m.function_static(
            "token_get_all(string $code, int $flags = 0): array",
            token_get_all,
        )
        .function_static("token_name(int $id): string", token_name);

        let vm = m.vm();
        php_vm::ext::ClassBuilder::new("PhpToken")
            .implements(vm, &["Stringable"])
            .prop("id", acc::PUBLIC, Some("int"), None)
            .prop("text", acc::PUBLIC, Some("string"), None)
            .prop("line", acc::PUBLIC, Some("int"), None)
            .prop("pos", acc::PUBLIC, Some("int"), None)
            .method(
                "tokenize(string $code, int $flags = 0): array",
                acc::PUBLIC | acc::STATIC,
                tokenize,
            )
            .method(
                "__construct(int $id, string $text, int $line = -1, int $pos = -1)",
                acc::PUBLIC | acc::FINAL,
                construct,
            )
            .method("is($kind): bool", acc::PUBLIC, is)
            .method("isIgnorable(): bool", acc::PUBLIC, is_ignorable)
            .method("getTokenName(): ?string", acc::PUBLIC, get_token_name)
            .method("__toString(): string", acc::PUBLIC, to_string)
            .register(vm);
    }
}

#[cfg(test)]
mod tests {
    use super::{token_type_name, Tokenizer};
    use php_vm::ext::Extension;
    use php_vm::{Vm, VmOptions};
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

    fn run_php(code: &str) -> String {
        let sink = Sink::default();
        let ext = Tokenizer;
        let exts: [&dyn Extension; 1] = [&ext];
        let mut vm = Vm::with_extensions(&VmOptions::default(), Box::new(sink.clone()), &exts);
        let src = format!("<?php\n{code}");
        vm.run_script(src.as_bytes(), "test.php");
        let out = sink.0.borrow().clone();
        String::from_utf8_lossy(&out).into_owned()
    }

    #[test]
    fn token_names() {
        assert_eq!(token_type_name(262), Some("T_STRING"));
        assert_eq!(token_type_name(402), Some("T_DOUBLE_COLON"));
        assert_eq!(token_type_name(412), None);
        assert_eq!(token_type_name(59), None);
        assert_eq!(token_type_name(0), None);
        assert_eq!(token_type_name(100_000), None);
    }

    #[test]
    fn single_char_tokens_are_interned_like_zstr_char() {
        let out = run_php(
            r#"
$t = token_get_all("<?php ;(),=.");
debug_zval_dump($t[1], $t[2], $t[3], $t[4], $t[5], $t[6]);
$p = PhpToken::tokenize("<?php ;");
debug_zval_dump($p[1]->text, $p[1]->getTokenName());
"#,
        );
        assert_eq!(
            out,
            concat!(
                "string(1) \";\" interned\n",
                "string(1) \"(\" interned\n",
                "string(1) \")\" interned\n",
                "string(1) \",\" interned\n",
                "string(1) \"=\" interned\n",
                "string(1) \".\" interned\n",
                "string(1) \";\" interned\n",
                "string(1) \";\" interned\n",
            )
        );
    }

    #[test]
    fn token_parse_reclassifies_identifiers_and_preserves_errors_and_halt_compiler() {
        let out = run_php(
            r#"
function n($a) { $n = 0; foreach ($a as $_) { $n++; } return $n; }
$code = '<?php namespace list; class A { const FOR = 1; public function array() {} } A::class; A::FOR; f(match: 1); readonly();';
foreach (PhpToken::tokenize($code, TOKEN_PARSE) as $tok) {
    if ($tok->id === T_STRING) {
        echo $tok->text, '@', $tok->pos, ' ';
    }
}
echo "\n";
try {
    token_get_all('<?php invalid code;', TOKEN_PARSE);
} catch (ParseError $e) {
    echo $e::class, ': ', $e->getMessage(), "\n";
}
$halt = "<?php __halt_compiler()?>\nabc";
$t1 = token_get_all($halt);
$t2 = token_get_all($halt, TOKEN_PARSE);
$t3 = PhpToken::tokenize($halt);
echo $t1[n($t1) - 1][2], '|', $t2[n($t2) - 1][2], '|', $t3[n($t3) - 1]->line, "\n";
"#,
        );
        assert_eq!(
            out,
            concat!(
                "list@16 A@28 FOR@38 array@63 A@76 class@79 A@86 FOR@89 f@94 match@96 readonly@107 \n",
                "ParseError: syntax error, unexpected identifier \"code\"\n",
                "2|2|2\n",
            )
        );
    }

    #[test]
    fn php_token_subclasses_direct_and_fallback_paths() {
        let out = run_php(
            r#"
function n($a) { $n = 0; foreach ($a as $_) { $n++; } return $n; }
class SubPlain extends PhpToken {
    public int $extra = 42;
}
class SubRef extends PhpToken {
    public array $extra = [1, 2];
}
class SubRedecl extends PhpToken {
    public int $id = 5;
}
class SubHook extends PhpToken {
    public int $id { get => 999; set => $this->id = $value; }
}
class SubBadDefault extends PhpToken {
    public $extra = UNKNOWN_CONST_FOR_TEST;
}
abstract class SubAbstract extends PhpToken {}

// First and second calls exercise lazy default evaluation and cached fast path.
$a1 = SubPlain::tokenize('<?php echo 1;');
$a2 = SubPlain::tokenize('<?php echo 2;');
echo n($a1), '|', $a1[0]->extra, '|', $a1[1]->id, '|', $a1[1]->text, '|', $a1[1]->line, '|', $a1[1]->pos, '|', $a2[3]->text, "\n";

$b1 = SubRef::tokenize('<?php echo 1;');
$b2 = SubRef::tokenize('<?php echo 2;');
echo n($b1), '|', n($b1[0]->extra), '|', n($b2[3]->extra), '|', $b2[3]->text, '|', $b2[3]->pos, "\n";

$c = SubRedecl::tokenize('<?php echo 1;');
echo $c[0]->id, '|', $c[1]->id, '|', $c[1]->text, "\n";

$h = SubHook::tokenize('<?php echo 1;');
echo $h[0]->id, "\n";

try {
    SubBadDefault::tokenize('<?php foo');
} catch (Error $e) {
    echo $e::class, ': ', $e->getMessage(), "\n";
}

try {
    SubAbstract::tokenize('<?php foo');
} catch (Error $e) {
    echo $e::class, ': ', $e->getMessage(), "\n";
}

echo n(token_get_all('')), '|', n(PhpToken::tokenize('')), "\n";
"#,
        );
        assert_eq!(
            out,
            concat!(
                "5|42|291|echo|1|6|2\n",
                "5|2|2|2|11\n",
                "394|291|echo\n",
                "999\n",
                "Error: Undefined constant \"UNKNOWN_CONST_FOR_TEST\"\n",
                "Error: Cannot instantiate abstract class SubAbstract\n",
                "0|0\n",
            )
        );
    }

    // Expected values: /usr/bin/php8.5. Heredoc text is only unescaped for
    // the parser, so its escape warns with TOKEN_PARSE alone.
    #[test]
    fn octal_overflow_warns_at_the_call_or_at_the_tokenized_line() {
        let out = run_php(
            r#"
$c = "<?php\n\$a = \"\\400\n\\777\"; \$b = <<<E\n\\400\nE;";
$x = token_get_all($c);
$x = PhpToken::tokenize($c);
$x = token_get_all($c, TOKEN_PARSE);
"#,
        );
        let at = |n: &str, place: &str| {
            format!("\nWarning: Octal escape sequence overflow \\{n} is greater than \\377 in {place}\n")
        };
        assert_eq!(
            out,
            [
                at("400", "test.php on line 4"),
                at("777", "test.php on line 4"),
                at("400", "test.php on line 5"),
                at("777", "test.php on line 5"),
                at("400", " on line 2"),
                at("777", " on line 3"),
                at("400", " on line 4"),
            ]
            .concat()
        );
    }
}
