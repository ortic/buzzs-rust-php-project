// Derived from php-src Zend/zend_partial.c. Similarity metric to original: 22%
//   Copyright © Zend Technologies Ltd., a subsidiary company of Perforce Software, Inc., and Contributors.
//   Authors: Arnaud Le Blanc <arnaud.lb@gmail.com>
// Rust port: Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// SPDX-License-Identifier: BSD-3-Clause
//! Partial function application (`f($a, ?)`, `f(?, b: ?)`, `f(1, ...)`),
//! after php-src's `Zend/zend_partial.c`.
//!
//! A partial application compiles to the usual call ops (`INIT_*`, the
//! sends, `ZEND_SEND_PLACEHOLDER` for each `?`), ended by
//! `ZEND_CALLABLE_CONVERT_PARTIAL` instead of the call. That op hands the
//! pending call to [`Vm::zend_partial_create`], which makes the Closure:
//! like php-src it generates the closure (`zp_compile`) and compiles it
//! with the compilers every file goes through, then binds the pre-bound
//! arguments as its lexical variables (`zp_bind`):
//!
//! ```php
//! $g = f($a, ?);   // static function ($b) use ($a) { return \f($a, $b); }
//! ```
//!
//! php-src builds the closure's AST and compiles that; here the closure is
//! rendered as the source text of that AST (`zend_ast_export`'s), which the
//! parser gives back as the same tree. Placeholders become parameters with
//! the target's names, types, defaults and `#[\SensitiveParameter]`, the
//! pre-bound arguments `use` variables, and a `...` placeholder adds the
//! remaining parameters (and forwards superfluous arguments when the target
//! is not variadic). The compiled closure is kept for the request
//! (`EG(partial_function_application_cache)`), keyed by its source.

use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::rc::Rc;

use php_runtime::{KeyRef, Obj, Value, ZArray, ZStr};

use crate::class::{AttributeInfo, Class, ConstExpr};
use crate::func::{flags, Fun, Func};
use crate::opcode::ParamInfo;
use crate::types::{mask, TypeDecl, TypeMember};
use crate::vm::{Vm, VmResult};
use crate::zend_compile::ZEND_PARTIAL_USES_VARIADIC_PLACEHOLDER;

/// Placeholder bookkeeping of a pending partial call on the old protocol's
/// calls (`PendingCallExtra::pfa`), which no call sets now.
#[derive(Clone, Debug, Default)]
pub struct PfaArgs {
    /// Argument offsets holding a placeholder.
    pub placeholders: Vec<bool>,
    /// Named placeholders in syntax order (`named_positions`).
    pub named_order: Vec<ZStr>,
    /// Named placeholders that matched no parameter (variadic targets).
    pub unknown_named: Vec<ZStr>,
}

/// One argument slot of the pending call (`argv[offset]`).
#[derive(Debug)]
pub(crate) enum PfaArg {
    /// `Z_IS_PLACEHOLDER_P`: a `?` (or one a `...` adds).
    Placeholder,
    /// `Z_ISUNDEF`: skipped by named arguments, or past the arguments.
    Undef,
    /// A pre-bound argument (a reference for a parameter taken by one).
    Value(Value),
}

impl PfaArg {
    fn is_placeholder(&self) -> bool {
        matches!(self, PfaArg::Placeholder)
    }

    fn is_undef(&self) -> bool {
        matches!(self, PfaArg::Undef)
    }
}

/// The function a partial application applies, as its call's frame holds
/// it: `call->func`, `call->This` (an object, else the called scope) and,
/// for a closure's call, the closure.
pub(crate) struct PfaTarget {
    /// The function (a closure's: its function).
    pub func: Func,
    /// `Z_OBJ(call->This)`.
    pub this: Option<Obj>,
    /// `Z_CE(call->This)` when it holds no object.
    pub called: Option<Rc<Class>>,
    /// `function->common.scope`.
    pub scope: Option<Rc<Class>>,
    /// `ZEND_CLOSURE_OBJECT(function)`: the closure applied (a real or a
    /// fake one: `ZEND_ACC_CLOSURE`).
    pub closure: Option<Obj>,
    /// `ZEND_ACC_CALL_VIA_TRAMPOLINE`: a `__call`/`__callStatic`
    /// trampoline, the name it was called by.
    pub trampoline: Option<ZStr>,
    /// `zend_get_closure_invoke_method`: `Closure::__invoke` of the closure
    /// that is `this` (`ZEND_ACC_CALL_VIA_HANDLER`, `ZEND_ACC_USER_ARG_INFO`:
    /// the closure's parameters, no default known), `func` its function.
    pub invoke: bool,
}

/// What the creating frame gives the partial application.
pub(crate) struct PfaSite<'a> {
    /// `EX(func)->common.scope`.
    pub scope: Option<Rc<Class>>,
    /// `EX(func)->op_array.filename`: the generated closure's file.
    pub filename: &'a ZStr,
    /// The executed line (`zend_get_executed_lineno`): the closure's.
    pub line: u32,
    /// The PFA's name (`zend_compile_partial_name`).
    pub name: &'a ZStr,
    /// `ZEND_PARTIAL_*` flags.
    pub flags: u32,
    /// `const_args`: arguments compiled into the closure as constants
    /// (only opcache's optimizer marks any).
    pub const_args: u32,
    /// `ZEND_ARG_USES_STRICT_TYPES()` of the creating frame (`zp_bind`'s
    /// `current_frame` type checks).
    pub strict: bool,
}

/// A generated closure's file, name and source.
type CacheKey = (Vec<u8>, Vec<u8>, Vec<u8>);

thread_local! {
    /// `EG(partial_function_application_cache)`: the closures generated in
    /// this request, by their file, name and source.
    static CACHE: RefCell<HashMap<CacheKey, Fun>> = RefCell::new(HashMap::new());
}

/// Empties [`CACHE`] (request shutdown).
pub(crate) fn clear_request_cache() {
    let old = CACHE.with(|c| {
        let mut c = c.borrow_mut();
        if c.is_empty() {
            None
        } else {
            Some(std::mem::take(&mut *c))
        }
    });
    drop(old);
}

/// `zp_is_const_arg`.
fn is_const_arg(const_args: u32, offset: usize) -> bool {
    offset < 32 && const_args & (1 << offset) != 0
}

/// The function as `zp_compile` reads it (`function->common`).
#[allow(clippy::struct_excessive_bools)] // `fn_flags`, as C reads them
struct FnInfo<'a> {
    /// `function_name`.
    name: ZStr,
    /// `get_function_or_method_name()`.
    display: String,
    /// `arg_info`: the declared parameters, then the variadic one.
    params: &'a [ParamInfo],
    /// `num_args` (the variadic parameter not counted).
    num_args: usize,
    /// `required_num_args`.
    required: usize,
    /// `fn_flags`.
    flags: u32,
    /// `ZEND_INTERNAL_FUNCTION`.
    internal: bool,
    /// `ZEND_ACC_CLOSURE`.
    closure: bool,
    /// The return type (`ZEND_ACC_HAS_RETURN_TYPE`).
    return_type: Option<&'a TypeDecl>,
    /// `attributes`.
    attributes: &'a [AttributeInfo],
    /// The namespace its constant expressions resolve in.
    namespace: Vec<u8>,
    /// `ZEND_ACC2_FORBID_DYN_CALLS`.
    forbid_dynamic: bool,
    /// `ZEND_ACC_USER_ARG_INFO` of an internal function: no default known.
    user_arg_info: bool,
}

impl FnInfo<'_> {
    fn variadic(&self) -> bool {
        self.flags & flags::VARIADIC != 0
    }

    /// `arg_info[MIN(offset, num_args)]`.
    fn arg_info(&self, offset: usize) -> Option<&ParamInfo> {
        self.params.get(offset.min(self.num_args))
    }

    /// `zp_arg_must_be_sent_by_ref` (`offset` from 0).
    fn by_ref(&self, offset: usize) -> bool {
        match self.params.get(offset) {
            Some(p) if offset < self.num_args => p.by_ref,
            _ => self.variadic() && self.params.get(self.num_args).is_some_and(|p| p.by_ref),
        }
    }
}

/// The `__call`/`__callStatic` trampoline's parameter
/// (`zend_get_call_trampoline_func`'s `trampoline_arg_info`):
/// `mixed ...$arguments`.
fn trampoline_params() -> Vec<ParamInfo> {
    vec![ParamInfo {
        name: ZStr::from("arguments"),
        by_ref: false,
        variadic: true,
        ty: Some(TypeDecl::mixed()),
        has_default: false,
        default_text: None,
        promote: 0,
        sensitive: false,
        default_expr: None,
        doc_comment: None,
        attributes: crate::few::Few::new(),
    }]
}

/// The namespace of a function or class name (`NS\f` → `NS`).
fn namespace_of(name: &[u8]) -> Vec<u8> {
    let b = match name.iter().position(|&c| c == 0) {
        Some(p) => &name[..p],
        None => name,
    };
    match b.iter().rposition(|&c| c == b'\\') {
        Some(p) => b[..p].to_vec(),
        None => Vec::new(),
    }
}

/// The namespace a user function's constant expressions resolve in: its
/// class's, else its own name's; a closure's from the class it was
/// declared in, or the function its name gives (`{closure:NS\f():3}`).
fn function_namespace(f: &Func, scope: Option<&Rc<Class>>) -> Vec<u8> {
    let Func::User(u) = f else {
        return Vec::new();
    };
    if u.is_closure() {
        if let Some(cn) = &u.class_name {
            return namespace_of(cn.as_bytes());
        }
        if let Some(inner) = u.name.as_bytes().strip_prefix(b"{closure:") {
            if let Some(end) = inner.iter().position(|&c| c == b'(' || c == b':') {
                return namespace_of(&inner[..end]);
            }
        }
        return Vec::new();
    }
    if let Some(s) = scope {
        return namespace_of(s.name.as_bytes());
    }
    namespace_of(u.name.as_bytes())
}

/// A string literal of PHP source with the bytes of `s`: single-quoted
/// (`\` and `'` escaped), or, for bytes that are not UTF-8, double-quoted
/// with every byte a `\x` escape.
fn quote(s: &[u8]) -> String {
    if let Ok(t) = std::str::from_utf8(s) {
        let mut out = String::with_capacity(t.len() + 2);
        out.push('\'');
        for c in t.chars() {
            if c == '\\' || c == '\'' {
                out.push('\\');
            }
            out.push(c);
        }
        out.push('\'');
        out
    } else {
        let mut out = String::from("\"");
        for &c in s {
            let _ = write!(out, "\\x{c:02x}");
        }
        out.push('"');
        out
    }
}

/// Whether `s` is a label (`[a-zA-Z_\x80-\xff][a-zA-Z0-9_\x80-\xff]*`), a
/// member name written as is.
fn is_label(s: &[u8]) -> bool {
    let start = |c: u8| c.is_ascii_alphabetic() || c == b'_' || c >= 0x80;
    s.first().is_some_and(|&c| start(c))
        && s.iter().all(|&c| start(c) || c.is_ascii_digit())
        && std::str::from_utf8(s).is_ok()
}

/// A member name as source: the label, else `{'…'}`.
fn member(name: &[u8]) -> String {
    if is_label(name) {
        php_runtime::message::text(name).into_owned()
    } else {
        format!("{{{}}}", quote(name))
    }
}

/// The source of a literal value (`zend_ast_create_zval`), or `None` for
/// a value no literal writes (an object).
fn literal(v: &Value) -> Option<String> {
    use php_runtime::Kind;
    Some(match v.kind() {
        Kind::Undef | Kind::Null => "null".into(),
        Kind::Bool(b) => if *b { "true" } else { "false" }.into(),
        Kind::Int(i) => {
            if *i == i64::MIN {
                "\\PHP_INT_MIN".into()
            } else {
                i.to_string()
            }
        }
        Kind::Float(f) => {
            if f.is_nan() {
                "\\NAN".into()
            } else if f.is_infinite() {
                if *f > 0.0 { "\\INF" } else { "-\\INF" }.into()
            } else {
                let s = format!("{f:?}");
                if s.contains(['.', 'e', 'E']) {
                    s
                } else {
                    format!("{s}.0")
                }
            }
        }
        Kind::Str(s) => quote(s.as_bytes()),
        Kind::Array(a) => {
            let mut out = String::from("[");
            for (i, (k, v)) in a.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                match k.kind() {
                    KeyRef::Int(n) => {
                        let _ = write!(out, "{n} => ");
                    }
                    KeyRef::Str(s) => {
                        out.push_str(&quote(s.as_bytes()));
                        out.push_str(" => ");
                    }
                }
                out.push_str(&literal(v)?);
            }
            out.push(']');
            out
        }
        Kind::Reference(r) => return literal(&r.get()),
        _ => return None,
    })
}

/// `zp_type_to_ast`: a type as source, class names fully qualified
/// (`self`, `parent` and `static` as written).
fn type_source(t: &TypeDecl) -> String {
    let class = |n: &ZStr| -> String {
        let b = n.as_bytes();
        if b.eq_ignore_ascii_case(b"self")
            || b.eq_ignore_ascii_case(b"parent")
            || b.eq_ignore_ascii_case(b"static")
        {
            return n.to_string_lossy();
        }
        let b = b.strip_prefix(b"\\").unwrap_or(b);
        format!("\\{}", php_runtime::message::text(b))
    };
    let group = |g: &[ZStr]| g.iter().map(&class).collect::<Vec<_>>().join("&");
    let mut parts: Vec<String> = Vec::new();
    if t.is_pure_intersection() {
        if let Some(g) = t.intersections.first() {
            return group(g);
        }
    }
    if t.members.is_empty() {
        for g in &t.intersections {
            parts.push(format!("({})", group(g)));
        }
        for c in &t.classes {
            parts.push(class(c));
        }
    } else {
        for m in &t.members {
            match *m {
                TypeMember::Class(i) => parts.push(class(&t.classes[i])),
                TypeMember::Intersection(i) => {
                    parts.push(format!("({})", group(&t.intersections[i])));
                }
                // `iterable` is `Traversable|array` (its own bit is not
                // carried over: `zp_type_to_ast`).
                TypeMember::Iterable => parts.push("\\Traversable".into()),
            }
        }
    }
    let m = t.mask;
    if m & mask::ANY == mask::ANY {
        parts.push("mixed".into());
        return parts.join("|");
    }
    if m & mask::ITERABLE != 0 && !parts.iter().any(|p| p == "\\Traversable") {
        parts.push("\\Traversable".into());
    }
    if m & mask::BOOL == mask::BOOL {
        parts.push("bool".into());
    } else {
        if m & mask::FALSE != 0 {
            parts.push("false".into());
        }
        if m & mask::TRUE != 0 {
            parts.push("true".into());
        }
    }
    for (bit, name) in [
        (mask::NULL, "null"),
        (mask::LONG, "int"),
        (mask::DOUBLE, "float"),
        (mask::STRING, "string"),
        (mask::ARRAY | mask::ITERABLE, "array"),
        (mask::OBJECT, "object"),
        (mask::CALLABLE, "callable"),
        (mask::VOID, "void"),
        (mask::STATIC, "static"),
        (mask::NEVER, "never"),
    ] {
        if m & bit != 0 {
            parts.push(name.into());
        }
    }
    parts.join("|")
}

/// The source of a `$name` variable.
fn var(name: &[u8]) -> String {
    format!("${}", php_runtime::message::text(name))
}

/// `zp_names`: the name of every variable of the generated closure.
#[derive(Default)]
struct Names {
    variadic_param: Option<Vec<u8>>,
    extra_named_params: Option<Vec<u8>>,
    inner_closure: Option<Vec<u8>>,
    /// One per argument offset.
    params: Vec<Option<Vec<u8>>>,
}

impl Names {
    /// `zp_name_exists`.
    fn exists(&self, name: &[u8]) -> bool {
        self.params.iter().flatten().any(|p| p == name)
            || self.variadic_param.as_deref() == Some(name)
            || self.extra_named_params.as_deref() == Some(name)
            || self.inner_closure.as_deref() == Some(name)
    }

    /// `name`, else `name` with the first number from `n` up that is free.
    fn fresh(&self, name: &[u8], n: u32) -> Vec<u8> {
        if !self.exists(name) {
            return name.to_vec();
        }
        let mut n = n;
        loop {
            let mut cand = name.to_vec();
            cand.extend_from_slice(n.to_string().as_bytes());
            if !self.exists(&cand) {
                return cand;
            }
            n += 1;
        }
    }
}

impl Vm {
    /// `get_function_or_method_name()` of the target.
    fn pfa_display(scope: Option<&Rc<Class>>, name: &ZStr) -> String {
        match scope {
            Some(c) => format!("{}::{}", c.name.to_string_lossy(), name.to_string_lossy()),
            None => name.to_string_lossy(),
        }
    }

    /// `zend_argument_error_ex` / `zend_argument_type_error_ex`: the
    /// message's head, `f(): Argument #n ($name)` (no name past the
    /// declared parameters).
    fn pfa_arg_head(info: &FnInfo<'_>, offset: usize) -> String {
        let mut s = format!("{}(): Argument #{}", info.display, offset + 1);
        if offset < info.num_args {
            if let Some(p) = info.params.get(offset) {
                let _ = write!(s, " (${})", p.name.to_string_lossy());
            }
        }
        s
    }

    /// `zp_get_param_default_value`: the source of parameter `offset`'s
    /// default, or the `ArgumentCountError` "must be passed explicitly,
    /// because the default value is not known".
    fn pfa_default(&mut self, info: &FnInfo<'_>, offset: usize) -> VmResult<String> {
        let p = info.params.get(offset).filter(|_| !info.user_arg_info);
        let text = p.and_then(|p| {
            if !p.has_default && p.default_text.is_none() {
                return None;
            }
            let t = p.default_text()?.trim();
            (!t.is_empty() && (!info.internal || t != "UNKNOWN")).then(|| t.to_string())
        });
        if let Some(t) = text {
            return Ok(t);
        }
        // A user function's literal default without its text.
        if let Some(Some(ConstExpr::Value(v))) = p.map(|p| p.default_expr.as_deref()) {
            if let Some(l) = literal(v) {
                return Ok(l);
            }
        }
        let head = Self::pfa_arg_head(info, offset);
        Err(self.throw_error(
            "ArgumentCountError",
            &format!("{head} must be passed explicitly, because the default value is not known"),
        ))
    }

    /// `zend_partial_create`: the Closure of a partial application of
    /// `target` with the arguments of its pending call (`argv`, the
    /// placeholders marked; `extra_named` the named ones collected for a
    /// variadic; `named_positions` the syntax order of the named
    /// placeholders). Errors (the target refusing dynamic calls, too few
    /// or too many arguments, a default not known, a pre-bound argument of
    /// the wrong type) are thrown; the arguments go with them.
    #[allow(clippy::too_many_lines, clippy::similar_names)] // C's `argc`/`argv`
    pub(crate) fn zend_partial_create(
        &mut self,
        site: &PfaSite<'_>,
        target: &PfaTarget,
        argv: Vec<PfaArg>,
        extra_named: Option<ZArray>,
        named_positions: Option<&ZArray>,
    ) -> VmResult<Value> {
        let tparams;
        let info = {
            let func = &target.func;
            let (params, name, fl) = match &target.trampoline {
                Some(called) => {
                    tparams = trampoline_params();
                    // `ZEND_ACC_CALL_VIA_TRAMPOLINE | ZEND_ACC_PUBLIC |
                    // ZEND_ACC_VARIADIC`, and the magic method's
                    // `RETURN_REFERENCE`/`DEPRECATED`/`NODISCARD`.
                    let keep =
                        func.flags() & (flags::RETURN_REF | flags::DEPRECATED | flags::NODISCARD);
                    let st = if target.this.is_none() {
                        flags::STATIC
                    } else {
                        0
                    };
                    (
                        &tparams[..],
                        called.clone(),
                        flags::PUBLIC | flags::VARIADIC | keep | st,
                    )
                }
                // `Closure::__invoke`: `ZEND_ACC_PUBLIC | ZEND_ACC_CALL_VIA_HANDLER`
                // and the closure's `RETURN_REFERENCE`/`VARIADIC`.
                None if target.invoke => (
                    func.params(),
                    ZStr::from("__invoke"),
                    flags::PUBLIC | (func.flags() & (flags::RETURN_REF | flags::VARIADIC)),
                ),
                None => (func.params(), func.name().clone(), func.flags()),
            };
            let variadic = params.last().is_some_and(|p| p.variadic);
            let num_args = params.len() - usize::from(variadic);
            let lc = name.as_bytes().to_ascii_lowercase();
            FnInfo {
                display: Self::pfa_display(target.scope.as_ref(), &name),
                user_arg_info: target.invoke,
                params,
                num_args,
                required: if target.trampoline.is_some() {
                    0
                } else {
                    usize::try_from(func.required()).unwrap_or(0)
                },
                flags: if variadic {
                    fl | flags::VARIADIC
                } else {
                    fl & !flags::VARIADIC
                },
                internal: !func.is_user() || target.invoke,
                closure: target.closure.is_some(),
                return_type: if target.trampoline.is_some() {
                    None
                } else {
                    func.return_type()
                },
                attributes: match func {
                    Func::User(u) if target.trampoline.is_none() && !target.invoke => {
                        &u.attributes[..]
                    }
                    _ => &[],
                },
                namespace: function_namespace(func, target.scope.as_ref()),
                forbid_dynamic: !func.is_user()
                    && target.scope.is_none()
                    && target.trampoline.is_none()
                    && matches!(
                        lc.as_slice(),
                        b"func_num_args"
                            | b"func_get_arg"
                            | b"func_get_args"
                            | b"get_defined_vars"
                            | b"extract"
                            | b"compact"
                    ),
                name,
            }
        };
        let src = self.pfa_source(
            site,
            target,
            &info,
            &argv,
            extra_named.as_ref(),
            named_positions,
        );
        let src = match src {
            Ok(s) => s,
            Err(e) => {
                // `zp_free_unbound_args`, the extra named arguments with them.
                drop(argv);
                drop(extra_named);
                return Err(e);
            }
        };
        // `zp_get_op_array`: the request's cache, else `zp_compile`.
        let key = (
            site.filename.as_bytes().to_vec(),
            site.name.as_bytes().to_vec(),
            src,
        );
        let cached = CACHE.with(|c| c.borrow().get(&key).cloned());
        let f = if let Some(f) = cached {
            f
        } else {
            let Some(f) = self.compile_pfa_closure(&key.2, site.filename, site.name)? else {
                return Err(self.fatal(&format!(
                    "the partial application {} does not run on C's ops yet",
                    site.name.to_string_lossy()
                )));
            };
            // (`ZEND_ACC_NEVER_CACHE`: a trampoline's closure is keyed by its
            // source, which names the method called.)
            CACHE.with(|c| c.borrow_mut().insert(key, f.clone()));
            f
        };
        // `zend_partial_create`: the function's scope (a magic method's:
        // the creating scope), the called scope, the object unless the
        // applied closure is static.
        // (`ZEND_ACC_CALL_VIA_HANDLER`, `Closure::__invoke`'s, is the
        // trampoline's bit.)
        let scope = if target.trampoline.is_some() || target.invoke {
            site.scope.clone()
        } else {
            target.scope.clone()
        };
        let called = match &target.this {
            Some(o) => Some(crate::object::class_of(o).clone()),
            None => target.called.clone(),
        };
        let static_closure = info.closure && info.flags & flags::STATIC != 0;
        let object = if static_closure {
            None
        } else {
            target.this.clone()
        };
        let o = self.zend_create_partial_closure(&f, scope, called, object, info.closure);
        // `zp_bind`: the applied closure first, the pre-bound arguments
        // (each checked against its parameter's type, coerced as the
        // creating frame's `strict_types` says), the extra named
        // arguments last.
        let mut idx = 0usize;
        if let Some(c) = &target.closure {
            Vm::zend_closure_bind_var(&o, idx, Value::Object(c.clone()));
            idx += 1;
        }
        let tscope = info_scope(target);
        for (offset, arg) in argv.into_iter().enumerate() {
            let PfaArg::Value(mut v) = arg else {
                continue;
            };
            if is_const_arg(site.const_args, offset) {
                continue;
            }
            let param = if offset < info.num_args {
                info.params.get(offset)
            } else if info.variadic() {
                info.params.get(info.num_args)
            } else {
                None
            };
            if let Some(ty) = param.and_then(|p| p.ty.as_ref()) {
                let ctx = crate::typecheck::TypeCtx {
                    scope: tscope.as_ref(),
                    called: None,
                    strict: site.strict,
                    internal_arg: None,
                };
                if !self.verify_type(ty, &mut v, &ctx)? {
                    let need = type_need(ty, tscope.as_ref());
                    let given = crate::typecheck::given_type(&v.deref());
                    let head = Self::pfa_arg_head(&info, offset);
                    drop(o);
                    return Err(self.throw_error(
                        "TypeError",
                        &format!("{head} must be of type {need}, {given} given"),
                    ));
                }
            }
            Vm::zend_closure_bind_var(&o, idx, v);
            idx += 1;
        }
        if let Some(extra) = extra_named {
            Vm::zend_closure_bind_var(&o, idx, Value::Array(extra));
        }
        Ok(Value::Object(o))
    }

    /// `zp_args_check`, then `zp_compile`'s closure, as source: its
    /// parameters (the placeholders, positional ones first, then the named
    /// ones in syntax order, then the ones a `...` adds), its `use`
    /// variables (the applied closure, the pre-bound arguments, the extra
    /// named ones) and the forwarding call.
    #[allow(clippy::too_many_lines, clippy::similar_names)] // C's `argc`/`argv`
    fn pfa_source(
        &mut self,
        site: &PfaSite<'_>,
        target: &PfaTarget,
        info: &FnInfo<'_>,
        argv: &[PfaArg],
        extra_named: Option<&ZArray>,
        named_positions: Option<&ZArray>,
    ) -> VmResult<Vec<u8>> {
        // `ZEND_ACC2_FORBID_DYN_CALLS`.
        if info.forbid_dynamic {
            return Err(self.throw_error(
                "Error",
                &format!("Cannot call {}() dynamically", info.name.to_string_lossy()),
            ));
        }
        let uses_variadic = site.flags & ZEND_PARTIAL_USES_VARIADIC_PLACEHOLDER != 0;
        // `zp_args_check`.
        if let Some(extra) = extra_named {
            for (k, v) in extra {
                if v.ty() == php_runtime::ty::PLACEHOLDER {
                    let k = match k.kind() {
                        KeyRef::Str(s) => s.to_string_lossy(),
                        KeyRef::Int(n) => n.to_string(),
                    };
                    return Err(self.throw_error(
                        "Error",
                        &format!(
                            "Cannot use named placeholder for unknown or variadic parameter ${k}"
                        ),
                    ));
                }
            }
        }
        let argc = argv.len();
        if argc < info.required {
            if !uses_variadic {
                let limit = if info.num_args <= info.required {
                    "exactly"
                } else {
                    "at least"
                };
                return Err(self.throw_error(
                    "ArgumentCountError",
                    &format!(
                        "Partial application of {}() expects {limit} {} arguments, {argc} given",
                        info.display, info.required
                    ),
                ));
            }
        } else if argc > info.num_args && !info.variadic() {
            return Err(self.throw_error(
                "ArgumentCountError",
                &format!(
                    "Partial application of {}() expects at most {} arguments, {argc} given",
                    info.display, info.num_args
                ),
            ));
        }
        // A `...` makes a placeholder of every parameter not given.
        let new_argc = if uses_variadic {
            argc.max(info.num_args)
        } else {
            argc
        };
        let mut placeholder: Vec<bool> = (0..new_argc)
            .map(|i| argv.get(i).is_some_and(PfaArg::is_placeholder))
            .collect();
        let undef = |i: usize| argv.get(i).is_none_or(PfaArg::is_undef);
        // The parameters' order.
        let mut num_params = 0usize;
        let mut map = vec![0usize; new_argc];
        let mut num_positional = 0usize;
        for offset in 0..argc {
            if !placeholder[offset] {
                continue;
            }
            num_params += 1;
            let named = info.arg_info(offset).and_then(|p| {
                named_positions?
                    .get_str(&p.name)
                    .and_then(Value::as_int)
                    .and_then(|n| usize::try_from(n).ok())
            });
            map[offset] = if let Some(n) = named {
                num_positional + n
            } else {
                num_positional += 1;
                num_positional - 1
            };
        }
        let mut num_required = num_params;
        if uses_variadic {
            for offset in 0..new_argc {
                if offset < argc && !undef(offset) {
                    continue;
                }
                placeholder[offset] = true;
                num_params += 1;
                let param_offset = num_params - 1;
                map[offset] = param_offset;
                // `zp_compute_num_required`.
                if offset < info.num_args {
                    if offset < info.required {
                        num_required = num_required.max(param_offset + 1);
                    }
                } else {
                    num_required = param_offset + 1;
                }
            }
        }
        let argc = new_argc;
        let is_bound = |i: usize| !placeholder[i] && !undef(i) && !is_const_arg(site.const_args, i);
        // `zp_assign_names`.
        let mut names = Names {
            params: vec![None; argc],
            ..Names::default()
        };
        for offset in 0..argc.min(info.num_args) {
            if placeholder[offset] {
                names.params[offset] = info.params.get(offset).map(|p| p.name.as_bytes().to_vec());
            }
        }
        let variadic_name = info
            .params
            .get(info.num_args)
            .filter(|_| info.variadic())
            .map(|p| p.name.as_bytes().to_vec());
        if uses_variadic && info.variadic() {
            names.variadic_param.clone_from(&variadic_name);
        }
        for offset in info.num_args..argc {
            if !placeholder[offset] {
                continue;
            }
            let orig = variadic_name.clone().unwrap_or_default();
            let mut n = 0u32;
            let new = loop {
                let mut cand = orig.clone();
                cand.extend_from_slice(n.to_string().as_bytes());
                if !names.exists(&cand) {
                    break cand;
                }
                n += 1;
            };
            names.params[offset] = Some(new);
        }
        for offset in 0..argc {
            if !is_bound(offset) {
                continue;
            }
            let orig = info
                .arg_info(offset)
                .map(|p| p.name.as_bytes().to_vec())
                .unwrap_or_default();
            let new = names.fresh(&orig, 2);
            names.params[offset] = Some(new);
        }
        if extra_named.is_some() {
            names.extra_named_params = Some(names.fresh(b"extra_named_params", 2));
        }
        if info.closure {
            names.inner_closure = Some(names.fresh(b"fn", 2));
        }
        // The `use` variables.
        let mut uses: Vec<String> = Vec::new();
        if let Some(n) = &names.inner_closure {
            uses.push(var(n));
        }
        // The parameters, by their place.
        let mut params: Vec<String> = vec![String::new(); num_params];
        for offset in 0..argc {
            if placeholder[offset] {
                let p = info.arg_info(offset);
                let mut s = String::new();
                if p.is_some_and(|p| p.sensitive) {
                    s.push_str("#[\\SensitiveParameter] ");
                }
                if let Some(t) = p.and_then(ParamInfo::arginfo_type) {
                    s.push_str(&type_source(&t));
                    s.push(' ');
                }
                if info.by_ref(offset) {
                    s.push('&');
                }
                let name = names.params[offset].clone().unwrap_or_default();
                s.push_str(&var(&name));
                if map[offset] >= num_required {
                    let d = self.pfa_default(info, offset)?;
                    s.push_str(" = ");
                    s.push_str(&d);
                }
                params[map[offset]] = s;
            } else if is_bound(offset) {
                let name = names.params[offset].clone().unwrap_or_default();
                let mut s = String::new();
                if info.by_ref(offset) {
                    s.push('&');
                }
                s.push_str(&var(&name));
                uses.push(s);
            }
        }
        if let Some(n) = &names.extra_named_params {
            uses.push(var(n));
        }
        if uses_variadic && info.variadic() {
            let p = info.params.get(info.num_args);
            let mut s = String::new();
            if p.is_some_and(|p| p.sensitive) {
                s.push_str("#[\\SensitiveParameter] ");
            }
            if let Some(t) = p.and_then(ParamInfo::arginfo_type) {
                s.push_str(&type_source(&t));
                s.push(' ');
            }
            if info.by_ref(info.num_args) {
                s.push('&');
            }
            s.push_str("...");
            s.push_str(&var(names.variadic_param.as_deref().unwrap_or(b"args")));
            params.push(s);
        }
        let ret = info.return_type.map(type_source);
        // The body (`zp_compile_forwarding_call`; superfluous arguments
        // forwarded under `func_num_args()`, the cheap test, when a `...`
        // applies a function that is not variadic).
        let void = info
            .return_type
            .is_some_and(|t| t.mask & (mask::VOID | mask::NEVER) != 0);
        let mut call_body = |forward: bool| -> VmResult<String> {
            self.pfa_forwarding_call(
                site,
                target,
                info,
                argv,
                &placeholder,
                &names,
                num_params,
                forward,
                void,
            )
        };
        let body = if uses_variadic && !info.variadic() {
            let plain = call_body(false)?;
            let fwd = call_body(true)?;
            format!("if (\\func_num_args() <= {num_params}) {{ {plain} }} else {{ {fwd} }}")
        } else {
            call_body(false)?
        };
        // `#[\NoDiscard]` inherited.
        let mut attrs = String::new();
        let nodiscard = info.attributes.iter().find(|a| {
            a.name
                .as_bytes()
                .strip_prefix(b"\\")
                .unwrap_or(a.name.as_bytes())
                .eq_ignore_ascii_case(b"nodiscard")
        });
        if let Some(a) = nodiscard {
            attrs.push_str("#[\\NoDiscard");
            let args = attribute_args(a);
            if !args.is_empty() {
                let _ = write!(attrs, "({})", args.join(", "));
            }
            attrs.push_str("] ");
        } else if info.flags & flags::NODISCARD != 0 {
            attrs.push_str("#[\\NoDiscard] ");
        }
        // A static closure unless an object is bound (or a non-static
        // closure is applied).
        let non_static_closure = info.closure && info.flags & flags::STATIC == 0;
        let is_static = target.this.is_none() && !non_static_closure;
        let mut src = String::from("<?php ");
        if !info.namespace.is_empty() {
            let _ = write!(
                src,
                "namespace {}; ",
                php_runtime::message::text(&info.namespace)
            );
        }
        // On the executed line (`CG(zend_lineno)`).
        for _ in 1..site.line.max(1) {
            src.push('\n');
        }
        src.push_str(&attrs);
        if is_static {
            src.push_str("static ");
        }
        src.push_str("function ");
        if info.flags & flags::RETURN_REF != 0 {
            src.push('&');
        }
        let _ = write!(src, "({})", params.join(", "));
        if !uses.is_empty() {
            let _ = write!(src, " use ({})", uses.join(", "));
        }
        if let Some(r) = ret {
            let _ = write!(src, ": {r}");
        }
        let _ = write!(src, " {{ {body} }};");
        Ok(src.into_bytes())
    }

    /// `zp_compile_forwarding_call`: the statement calling the target with
    /// the closure's parameters and `use` variables (a missing optional
    /// argument its default, a missing required one the
    /// `ArgumentCountError` "not passed"), the extra named arguments and the
    /// variadic ones unpacked, or the superfluous ones (`forward`).
    #[allow(clippy::too_many_arguments, clippy::similar_names)] // C's `args`/`argv`
    fn pfa_forwarding_call(
        &mut self,
        site: &PfaSite<'_>,
        target: &PfaTarget,
        info: &FnInfo<'_>,
        argv: &[PfaArg],
        placeholder: &[bool],
        names: &Names,
        num_params: usize,
        forward: bool,
        void: bool,
    ) -> VmResult<String> {
        let is_assert = !info.closure
            && target.trampoline.is_none()
            && info.internal
            && info.name.as_bytes().eq_ignore_ascii_case(b"assert");
        let mut args: Vec<String> = Vec::new();
        if is_assert {
            // assert() is called dynamically (`call_user_func`): it would
            // print the generated code on failure otherwise.
            args.push("'assert'".into());
        }
        for (offset, ph) in placeholder.iter().enumerate() {
            let undef = argv.get(offset).is_none_or(PfaArg::is_undef);
            if undef && !ph {
                if offset < info.required {
                    let head = Self::pfa_arg_head(info, offset);
                    return Err(
                        self.throw_error("ArgumentCountError", &format!("{head} not passed"))
                    );
                }
                args.push(self.pfa_default(info, offset)?);
            } else if !ph && is_const_arg(site.const_args, offset) {
                // A constant argument, burned into the closure: checked
                // against its parameter's type ahead of time, on a copy a
                // scalar check may coerce.
                let mut v = match argv.get(offset) {
                    Some(PfaArg::Value(v)) => v.clone(),
                    _ => Value::Null,
                };
                let param = if offset < info.num_args {
                    info.params.get(offset)
                } else if info.variadic() {
                    info.params.get(info.num_args)
                } else {
                    None
                };
                if let Some(ty) = param.and_then(|p| p.ty.as_ref()) {
                    let ctx = crate::typecheck::TypeCtx {
                        scope: target.scope.as_ref(),
                        called: None,
                        strict: site.strict,
                        internal_arg: None,
                    };
                    if !self.verify_type(ty, &mut v, &ctx)? {
                        let need = type_need(ty, target.scope.as_ref());
                        let given = crate::typecheck::given_type(&v.deref());
                        let head = Self::pfa_arg_head(info, offset);
                        return Err(self.throw_error(
                            "TypeError",
                            &format!("{head} must be of type {need}, {given} given"),
                        ));
                    }
                }
                args.push(literal(&v).unwrap_or_else(|| "null".into()));
            } else {
                args.push(var(names.params[offset].as_deref().unwrap_or_default()));
            }
        }
        if let Some(n) = &names.extra_named_params {
            args.push(format!("...{}", var(n)));
        }
        let uses_variadic = site.flags & ZEND_PARTIAL_USES_VARIADIC_PLACEHOLDER != 0;
        if uses_variadic {
            if info.variadic() {
                if let Some(n) = &names.variadic_param {
                    args.push(format!("...{}", var(n)));
                }
            } else if forward {
                args.push(format!("...\\array_slice(\\func_get_args(), {num_params})"));
            }
        }
        let args = args.join(", ");
        let name = target.trampoline.as_ref().unwrap_or(&info.name);
        let call = if is_assert {
            format!("\\call_user_func({args})")
        } else if info.closure {
            format!(
                "{}({args})",
                var(names.inner_closure.as_deref().unwrap_or(b"fn"))
            )
        } else if target.this.is_some() {
            format!("$this->{}({args})", member(name.as_bytes()))
        } else if target.called.is_some() || target.scope.is_some() {
            format!("static::{}({args})", member(name.as_bytes()))
        } else {
            let n = name
                .as_bytes()
                .strip_prefix(b"\\")
                .unwrap_or(name.as_bytes());
            format!("\\{}({args})", php_runtime::message::text(n))
        };
        Ok(if void {
            format!("{call};")
        } else {
            format!("return {call};")
        })
    }
}

/// `zend_type_to_string_resolved(type, scope)`: `self`/`parent` named.
fn type_need(ty: &TypeDecl, scope: Option<&Rc<Class>>) -> String {
    match scope {
        Some(s) => ty.display(Some(&s.name), s.parent.as_ref().map(|p| &p.name), None),
        None => ty.to_php_string(),
    }
}

/// The scope a pre-bound argument's type resolves `self`/`parent` in
/// (`function->common.scope`).
fn info_scope(target: &PfaTarget) -> Option<Rc<Class>> {
    target.scope.clone()
}

/// The arguments of an attribute, as source (`zp_attribute_to_ast`).
fn attribute_args(a: &AttributeInfo) -> Vec<String> {
    let mut out = Vec::new();
    for (i, (name, e)) in a.args.iter().enumerate() {
        let text = match e {
            ConstExpr::Value(v) => literal(v),
            ConstExpr::Native(f) => literal(&f()),
            ConstExpr::Code(_) => a.source.as_ref().and_then(|s| s.args.get(i).cloned()),
        };
        let Some(text) = text else { continue };
        match name {
            Some(n) => out.push(format!("{}: {text}", n.to_string_lossy())),
            None => out.push(text),
        }
    }
    out
}
