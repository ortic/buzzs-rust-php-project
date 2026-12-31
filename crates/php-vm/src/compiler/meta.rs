// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Standalone declaration-metadata context ([`DeclMeta`]).
//!
//! Holds only the namespace/use tables, class/function context stack,
//! attribute validation, type resolution, constant folding, and C-ops
//! constant-expression compilation needed by [`crate::decl_builder`] — with
//! zero dependency on the legacy [`super::Compiler`], [`super::FnCtx`], or
//! [`crate::opcode::Op`].

use super::decl::is_superglobal_or_globals;
use super::{
    dirname, intern_array_strings, ns_join, stack, with_lower, CResult, ClassCtx, CompileError,
    CompileOptions, CtConstants, FnKind, FxMap, SYMBOL_CLASS, SYMBOL_CONST, SYMBOL_FUNCTION,
};
use crate::ast::{self, Expr, ExprKind, InterpPart, MagicConst, Name, NameKind};
use crate::class::{AttributeInfo, ConstExpr};
use crate::func::{flags, UserFunction};
use crate::opcode::{Code, DeclTable, OpArray, ParamInfo};
use crate::types::mask;
use php_runtime::{Owned, Value, ZArray, ZStr};
use std::rc::Rc;

/// Lightweight active-function identity for magic constants (`__FUNCTION__`,
/// `__METHOD__`), parameter-deprecation messages, and `self`/`parent` scope
/// checks without allocating a legacy [`super::FnCtx`].
#[derive(Clone, Debug)]
pub(crate) struct ActiveFn {
    pub kind: FnKind,
    pub func_name: ZStr,
    pub method_name: ZStr,
}

/// Metadata-only declaration state shared between [`crate::decl_builder`]
/// (standalone C-ops compilation) and [`super::Compiler`] (via `Deref`).
pub(crate) struct DeclMeta {
    pub filename: ZStr,
    pub namespace: Vec<u8>,
    pub class_uses: FxMap<Vec<u8>, Vec<u8>>,
    pub fn_uses: FxMap<Vec<u8>, Vec<u8>>,
    pub const_uses: FxMap<Vec<u8>, Vec<u8>>,
    /// `FC(seen_symbols)`: lower-case class/function names and constant
    /// names declared so far in the file, with their `ZEND_SYMBOL_*` kinds.
    pub seen_symbols: FxMap<Vec<u8>, u8>,
    pub strict_types: bool,
    pub classes: Vec<ClassCtx>,
    pub warnings: Vec<(i64, String, u32)>,
    pub anon_counter: u32,
    pub ct_constants: Option<CtConstants>,
    pub closure_name_opt: Option<ZStr>,
    pub source: Rc<[u8]>,
    /// Original source offsets cannot recover multibyte semantic text.
    pub multibyte: bool,
    /// Property name while compiling a property hook (`__PROPERTY__`).
    pub hook_prop: Option<Vec<u8>>,
    pub closure_depth: u32,
    /// Compiling a parameter default: a constant expression whose
    /// `self`/`parent` (in `new` and `X::C`) are only checked when it is
    /// evaluated, as `zend_compile_const_expr_*` do not call
    /// `zend_ensure_valid_class_fetch_type()`.
    pub in_const_default: bool,
    /// Compiling the value of a top-level `const` statement, which PHP
    /// evaluates as a constant-expression AST (`zend_compile_const_decl`).
    pub in_const_decl: bool,
    /// While compiling a function's or method's attributes: its display
    /// name (`foo()`, `C::m()`), which names the closures in the attribute
    /// arguments as `CG(active_op_array)` is already the function.
    pub attr_owner: Option<String>,
    /// `ZEND_COMPILE_NO_CONSTANT_SUBSTITUTION |
    /// ZEND_COMPILE_NO_PERSISTENT_CONSTANT_SUBSTITUTION`, set by
    /// `zend_compile_params` around a parameter default so that
    /// `ReflectionParameter::isDefaultValueConstant()` still sees the
    /// constant.
    pub no_const_subst: bool,
    /// Compiling a parameter's default: its magic constants are the
    /// function's (`CG(active_op_array)`).
    pub in_param_default: bool,
    /// Active function stack (`Main`, `Function`, `Method`, `Closure`,
    /// `ConstExpr`) for `__FUNCTION__`/`__METHOD__`, display names, and
    /// `self`/`parent` scope validation.
    pub active_fn: Vec<ActiveFn>,
    /// Compile-time `zend_check_stack_limit()` state.
    pub(crate) stack: stack::StackModel,
    /// `CG(class_table)` where another class's constants may be
    /// substituted; `None` where none may (opcache compiling the file).
    pub(crate) class_table: Option<super::ct_eval::CtClassTable>,
    /// The classes this file's compile has bound early so far.
    pub(crate) bound_classes: super::ct_eval::BoundClasses,
    /// [`CompileOptions::body_class_consts`], by class and constant.
    pub(crate) body_class_consts: FxMap<(u32, Vec<u8>), Value>,
    /// `EG(precision)` while compiling (`None` when not known): a float's
    /// text, which folding `.` of a float needs.
    pub(crate) precision: Option<i64>,
    /// `CG(active_op_array)` is a closure (`ZEND_ACC_CLOSURE`), whose scope
    /// is not known (`zend_is_scope_known`): a class declared in one does
    /// not substitute its `self::` constants into its declarations.
    pub(crate) in_closure_op_array: bool,
    /// While folding a function's `static` initializers: its `__FUNCTION__`
    /// and `__METHOD__` (`zend_try_ct_eval_magic_const` of its op array).
    pub(crate) static_magic: Option<(ZStr, ZStr)>,
}

impl DeclMeta {
    /// Creates a standalone [`DeclMeta`] for [`crate::decl_builder`], seeded
    /// with the file's options, `strict_types`, and an open `Main` context.
    pub(crate) fn new(program: &ast::Program, source: Rc<[u8]>, opts: &CompileOptions) -> Self {
        Self {
            filename: opts.filename.clone(),
            namespace: Vec::new(),
            class_uses: FxMap::default(),
            fn_uses: FxMap::default(),
            const_uses: FxMap::default(),
            seen_symbols: FxMap::default(),
            strict_types: opts.strict_types,
            classes: Vec::new(),
            warnings: Vec::new(),
            anon_counter: opts.anon_base,
            ct_constants: opts.ct_constants.clone(),
            closure_name_opt: opts.closure_name.clone(),
            source,
            multibyte: program.multibyte,
            hook_prop: None,
            closure_depth: 0,
            in_const_default: false,
            in_const_decl: false,
            attr_owner: None,
            no_const_subst: false,
            in_param_default: false,
            active_fn: vec![ActiveFn {
                kind: FnKind::Main,
                func_name: ZStr::empty(),
                method_name: ZStr::empty(),
            }],
            stack: stack::StackModel::new(opts.stack_limit),
            class_table: None,
            bound_classes: super::ct_eval::BoundClasses::default(),
            body_class_consts: FxMap::default(),
            precision: opts.precision,
            in_closure_op_array: false,
            static_magic: None,
        }
    }

    pub(crate) fn err<T>(&self, msg: impl Into<String>, line: u32) -> CResult<T> {
        Err(CompileError::new(msg, line, self.warnings.clone()))
    }

    /// The current class name (for `__CLASS__`, `self` in types).
    pub(crate) fn current_class(&self) -> Option<&ClassCtx> {
        self.classes.last()
    }

    pub(crate) fn fn_display_name(&self) -> String {
        if let Some(f) = self.active_fn.last() {
            if let Some(c) = self.classes.last() {
                if f.kind == FnKind::Method {
                    return format!("{}::{}", c.name, f.method_name);
                }
            }
            return f.func_name.to_string_lossy();
        }
        String::new()
    }

    pub(crate) fn ns_prefixed(&self, name: &[u8]) -> Vec<u8> {
        ns_join(&self.namespace, name)
    }

    pub(crate) fn ns_prefixed_pub(&self, name: &[u8]) -> Vec<u8> {
        ns_join(&self.namespace, name)
    }

    /// `zend_resolve_class_name`.
    pub(crate) fn resolve_class_name(&self, name: &Name) -> Vec<u8> {
        match name.kind {
            NameKind::FullyQualified => name.name.clone(),
            NameKind::Relative => self.ns_prefixed(&name.name),
            NameKind::Unqualified | NameKind::Qualified => {
                let (first, rest) = match name.name.iter().position(|&c| c == b'\\') {
                    Some(p) => (&name.name[..p], Some(&name.name[p..])),
                    None => (&name.name[..], None),
                };
                if let Some(imp) = with_lower(first, |k| self.class_uses.get(k)) {
                    let rest = rest.unwrap_or_default();
                    let mut v = Vec::with_capacity(imp.len() + rest.len());
                    v.extend_from_slice(imp);
                    v.extend_from_slice(rest);
                    return v;
                }
                self.ns_prefixed(&name.name)
            }
        }
    }

    /// Resolves a constant name: returns `(name, fallback)`.
    pub(crate) fn resolve_const_name(&self, name: &Name) -> (Vec<u8>, Option<Vec<u8>>) {
        match name.kind {
            NameKind::FullyQualified => (name.name.clone(), None),
            NameKind::Relative => (self.ns_prefixed(&name.name), None),
            NameKind::Qualified => (self.resolve_class_name(name), None),
            NameKind::Unqualified => {
                if let Some(imp) = self.const_uses.get(&name.name) {
                    return (imp.clone(), None);
                }
                if self.namespace.is_empty() {
                    (name.name.clone(), None)
                } else {
                    (self.ns_prefixed(&name.name), Some(name.name.clone()))
                }
            }
        }
    }

    /// `zend_register_seen_symbol`.
    pub(crate) fn register_seen_symbol(&mut self, name: Vec<u8>, kind: u8) {
        *self.seen_symbols.entry(name).or_insert(0) |= kind;
    }

    /// `zend_compile_const_decl` (`Zend/zend_compile.c`): `true`/`false`/`null`
    /// cannot be declared, nor a name imported by `use const` for another
    /// constant. Registers the name as seen.
    pub(crate) fn check_const_decl_name(
        &mut self,
        unqualified: &[u8],
        full: &[u8],
        line: u32,
    ) -> CResult<()> {
        if unqualified.eq_ignore_ascii_case(b"null")
            || unqualified.eq_ignore_ascii_case(b"true")
            || unqualified.eq_ignore_ascii_case(b"false")
        {
            return self.err(
                format!(
                    "Cannot redeclare constant '{}'",
                    php_runtime::message::text(unqualified)
                ),
                line,
            );
        }
        if self
            .const_uses
            .get(unqualified)
            .is_some_and(|import| import.as_slice() != full)
        {
            return self.err(
                format!(
                    "Cannot declare const {} because the name is already in use",
                    php_runtime::message::text(full)
                ),
                line,
            );
        }
        self.register_seen_symbol(full.to_vec(), SYMBOL_CONST);
        Ok(())
    }

    /// `zend_compile_use` (`Zend/zend_compile.c`) for one imported name.
    #[allow(clippy::too_many_lines)]
    pub(crate) fn add_use(
        &mut self,
        kind: ast::UseKind,
        full: &[u8],
        alias: Option<&[u8]>,
        line: u32,
    ) -> CResult<()> {
        let full = full.strip_prefix(b"\\").unwrap_or(full);
        let short = match alias {
            Some(a) => a.to_vec(),
            None => {
                if let Some(p) = full.iter().rposition(|&c| c == b'\\') {
                    full[p + 1..].to_vec()
                } else {
                    if self.namespace.is_empty() {
                        self.warnings.push((
                            2,
                            format!(
                                "The use statement with non-compound name '{}' has no effect",
                                php_runtime::message::text(full)
                            ),
                            line,
                        ));
                    }
                    full.to_vec()
                }
            }
        };
        let lookup = match kind {
            ast::UseKind::Const => short.clone(),
            _ => short.to_ascii_lowercase(),
        };
        match kind {
            ast::UseKind::Class => {
                let lc = &lookup;
                if super::decl::is_reserved_class_name(lc) {
                    return self.err(
                        format!(
                            "Cannot use {} as {} because '{}' is a special class name",
                            php_runtime::message::text(full),
                            php_runtime::message::text(&short),
                            php_runtime::message::text(&short)
                        ),
                        line,
                    );
                }
                if matches!(lc.as_slice(), b"_" | b"let" | b"is") {
                    self.warnings.push((
                        8192,
                        format!(
                            "Using \"{}\" as a class name is deprecated",
                            php_runtime::message::text(&short)
                        ),
                        line,
                    ));
                }
            }
            ast::UseKind::Function => {
                if matches!(lookup.as_slice(), b"let" | b"is") {
                    self.warnings.push((
                        8192,
                        format!(
                            "Using \"{}\" as a function name is deprecated since 8.6",
                            php_runtime::message::text(&short)
                        ),
                        line,
                    ));
                }
            }
            ast::UseKind::Const => {
                if short.len() <= 3
                    && matches!(short.to_ascii_lowercase().as_slice(), b"_" | b"let" | b"is")
                {
                    self.warnings.push((
                        8192,
                        format!(
                            "Using \"{}\" as a constant name is deprecated since 8.6",
                            php_runtime::message::text(&short)
                        ),
                        line,
                    ));
                }
            }
        }
        let (symbol, type_str) = match kind {
            ast::UseKind::Class => (SYMBOL_CLASS, ""),
            ast::UseKind::Function => (SYMBOL_FUNCTION, " function"),
            ast::UseKind::Const => (SYMBOL_CONST, " const"),
        };
        let check = if self.namespace.is_empty() {
            lookup.clone()
        } else {
            let mut v = Vec::with_capacity(self.namespace.len() + 1 + lookup.len());
            v.extend(self.namespace.iter().map(u8::to_ascii_lowercase));
            v.push(b'\\');
            v.extend_from_slice(&lookup);
            v
        };
        let seen = self
            .seen_symbols
            .get(&check)
            .is_some_and(|k| (k & symbol) != 0)
            && !full.eq_ignore_ascii_case(&check);
        let table = match kind {
            ast::UseKind::Class => &mut self.class_uses,
            ast::UseKind::Function => &mut self.fn_uses,
            ast::UseKind::Const => &mut self.const_uses,
        };
        if seen || table.contains_key(&lookup) {
            return self.err(
                format!(
                    "Cannot use{type_str} {} as {} because the name is already in use",
                    php_runtime::message::text(full),
                    php_runtime::message::text(&short)
                ),
                line,
            );
        }
        table.insert(lookup, full.to_vec());
        Ok(())
    }

    /// Whether a constant expression is currently being compiled.
    pub(crate) fn in_const_expr(&self) -> bool {
        self.active_fn
            .last()
            .is_some_and(|f| f.kind == FnKind::ConstExpr)
            || self.in_const_default
            || self.in_const_decl
    }

    /// `zend_ensure_valid_class_fetch_type()`: `self`/`parent`/`static`
    /// are rejected at compile time only where the scope is known
    /// (`zend_is_scope_known()`): not in closures, nor in file or eval
    /// code (which inherits the including scope), nor in traits; elsewhere
    /// the runtime fetch reports the error.
    pub(crate) fn ensure_valid_class_fetch(&self, what: &str, line: u32) -> CResult<()> {
        let in_closure = self
            .active_fn
            .iter()
            .rev()
            .take_while(|f| f.kind != FnKind::Main)
            .any(|f| f.kind == FnKind::Closure);
        if in_closure {
            return Ok(());
        }
        let Some(c) = self.classes.last() else {
            let kind = self
                .active_fn
                .iter()
                .rev()
                .map(|f| f.kind)
                .find(|k| *k != FnKind::ConstExpr)
                .unwrap_or(FnKind::Main);
            if kind == FnKind::Main {
                return Ok(());
            }
            return self.err(
                format!("Cannot use \"{what}\" when no class scope is active"),
                line,
            );
        };
        if what == "parent" && c.parent.is_none() && !c.is_trait {
            return self.err(
                "Cannot use \"parent\" when current class scope has no parent",
                line,
            );
        }
        Ok(())
    }

    pub(crate) fn ct_eval_const(&self, resolved: &[u8]) -> Option<Value> {
        if self.no_const_subst {
            return None;
        }
        self.ct_constants.as_ref()?.get(resolved)
    }

    /// Constant folding of simple expressions, after
    /// `zend_eval_const_expr()`'s `zend_check_stack_limit()`: past the
    /// limit nothing folds and the compiler reports the overflow.
    pub(crate) fn try_fold(&self, e: &Expr) -> Option<Value> {
        if !self.stack.enter(stack::FOLD_FRAME_BYTES) {
            return None;
        }
        let r = self.try_fold_inner(e);
        self.stack.leave(stack::FOLD_FRAME_BYTES);
        r
    }

    fn try_fold_inner(&self, e: &Expr) -> Option<Value> {
        match &e.kind {
            ExprKind::Int(i) => Some(Value::Int(*i)),
            ExprKind::Float(f) => Some(Value::Float(*f)),
            ExprKind::String(s) => Some(Value::Str(ZStr::from(s.as_slice()))),
            ExprKind::Const(n) => {
                if n.kind == NameKind::Unqualified && !self.const_uses.contains_key(&n.name) {
                    let w: &[u8] = &n.name;
                    if w.eq_ignore_ascii_case(b"true") {
                        return Some(Value::Bool(true));
                    }
                    if w.eq_ignore_ascii_case(b"false") {
                        return Some(Value::Bool(false));
                    }
                    if w.eq_ignore_ascii_case(b"null") {
                        return Some(Value::Null);
                    }
                }
                let (name, fb) = self.resolve_const_name(n);
                if n.kind != NameKind::Qualified {
                    let last = fb.as_deref().unwrap_or(&name);
                    if last.eq_ignore_ascii_case(b"true") {
                        return Some(Value::Bool(true));
                    }
                    if last.eq_ignore_ascii_case(b"false") {
                        return Some(Value::Bool(false));
                    }
                    if last.eq_ignore_ascii_case(b"null") {
                        return Some(Value::Null);
                    }
                }
                self.ct_eval_const(&name)
            }
            ExprKind::Unary { op, expr } => self.ct_eval_unary(*op, expr),
            ExprKind::Binary { op, left, right } => self.ct_eval_binary(*op, left, right),
            ExprKind::Conditional {
                cond, then, else_, ..
            } => self.ct_eval_conditional(cond, then.as_deref(), else_),
            ExprKind::Dim {
                base,
                index: Some(index),
            } => self.ct_eval_dim(base, index),
            ExprKind::Cast { kind, expr } => self.ct_eval_cast(*kind, expr),
            ExprKind::ClassConst { class, name } => self.ct_eval_class_const(class, name),
            ExprKind::Array { items, syntax } if *syntax != ast::ArraySyntax::List => {
                // `[]` is the shared empty array (`zend_try_ct_eval_array`).
                if items.is_empty() {
                    return Some(Value::Array(ZArray::new()));
                }
                let mut arr = ZArray::with_capacity(items.len());
                for it in items {
                    let it = it.as_ref()?;
                    if it.by_ref || it.unpack {
                        return None;
                    }
                    let v = self.try_fold(&it.value)?;
                    let t = arr.make_mut();
                    match &it.key {
                        None => {
                            t.push(v).ok()?;
                        }
                        Some(k) => match self.try_fold(k)?.into_owned() {
                            Owned::Int(i) => {
                                t.insert(i, v);
                            }
                            Owned::Str(s) => {
                                t.insert(php_runtime::ArrayKey::from_zstr(&s), v);
                            }
                            _ => return None,
                        },
                    }
                }
                Some(Value::Array(arr))
            }
            ExprKind::Interpolated(parts) => {
                let mut out = Vec::new();
                for p in parts {
                    match p {
                        InterpPart::Literal(s, _) => out.extend_from_slice(s),
                        InterpPart::Expr { .. } => return None,
                    }
                }
                Some(Value::Str(ZStr::from(out)))
            }
            ExprKind::ClassName(class) => self.fold_class_name(class),
            ExprKind::MagicConst(m) => self.fold_magic(*m, e.span.line),
            _ => None,
        }
    }

    pub(crate) fn fold_magic(&self, m: MagicConst, line: u32) -> Option<Value> {
        let s: Vec<u8> = match m {
            MagicConst::Line => return Some(Value::Int(i64::from(line))),
            MagicConst::File => self.filename.as_bytes().to_vec(),
            MagicConst::Dir => dirname(self.filename.as_bytes()),
            MagicConst::Namespace => self.namespace.clone(),
            MagicConst::Function => {
                return self.static_magic.as_ref().map(|m| Value::Str(m.0.clone()))
            }
            MagicConst::Method => {
                return self.static_magic.as_ref().map(|m| Value::Str(m.1.clone()))
            }
            MagicConst::Class => match self.current_class() {
                Some(c) if c.is_trait => return None,
                Some(c) => c.name.as_bytes().to_vec(),
                None => Vec::new(),
            },
            _ => return None,
        };
        Some(Value::Str(ZStr::from(s)))
    }

    fn fold_class_name(&self, class: &ast::ClassRef) -> Option<Value> {
        let ast::ClassRef::Name(n) = class else {
            return None;
        };
        let lc = n.name.to_ascii_lowercase();
        if n.kind != NameKind::Unqualified
            || !matches!(lc.as_slice(), b"self" | b"static" | b"parent")
        {
            return Some(Value::Str(ZStr::from(self.resolve_class_name(n))));
        }
        if lc.as_slice() != b"self" || self.active_fn.is_empty() || self.in_const_expr() {
            return None;
        }
        let c = self.current_class()?;
        (!c.is_trait && !c.is_anon && self.closure_depth == 0).then(|| Value::Str(c.name.clone()))
    }

    /// The attributes of a declaration starting on `decl_line` (or, with
    /// none, each on its own line): `zend_compile_attributes()` reports its
    /// own argument-list errors on `CG(zend_lineno)`, the declaration's line
    /// rather than the attribute's.
    pub(crate) fn attributes_at(
        &mut self,
        groups: &ast::Attributes,
        decl_line: Option<u32>,
    ) -> CResult<Vec<AttributeInfo>> {
        let mut out = Vec::new();
        for g in groups {
            for a in &g.attributes {
                let name = ZStr::from(self.resolve_class_name(&a.name));
                let mut args: Vec<(Option<ZStr>, ConstExpr)> = Vec::new();
                let mut texts: Vec<String> = Vec::new();
                if let Some(al) = &a.args {
                    if al.is_partial() {
                        return self.err(
                            "Cannot create Closure as attribute argument",
                            decl_line.unwrap_or(a.span.line),
                        );
                    }
                    let mut uses_named = false;
                    for arg in &al.args {
                        match &arg.kind {
                            ast::ArgKind::Positional(e) => {
                                if uses_named {
                                    return self.err(
                                        "Cannot use positional argument after named argument",
                                        decl_line.unwrap_or(arg.span.line),
                                    );
                                }
                                self.check_const_expr(e, true)?;
                                args.push((None, self.const_expr_zend(e)?));
                                texts.push(self.const_expr_text(e));
                            }
                            ast::ArgKind::Named { name, value } => {
                                uses_named = true;
                                let n = ZStr::from(name.name.as_ref());
                                if args.iter().any(|(k, _)| k.as_ref() == Some(&n)) {
                                    return self.err(
                                        format!(
                                            "Duplicate named parameter ${}",
                                            n.to_string_lossy()
                                        ),
                                        decl_line.unwrap_or(arg.span.line),
                                    );
                                }
                                self.check_const_expr(value, true)?;
                                args.push((Some(n), self.const_expr_zend(value)?));
                                texts.push(self.const_expr_text(value));
                            }
                            ast::ArgKind::Unpack(_) => {
                                return self.err(
                                    "Cannot use unpacking in attribute argument list",
                                    decl_line.unwrap_or(arg.span.line),
                                );
                            }
                            _ => {}
                        }
                    }
                }
                let source = (!texts.is_empty()).then(|| {
                    Rc::new(crate::class::AttributeSource {
                        namespace: ZStr::from(self.namespace.as_slice()),
                        args: texts,
                    })
                });
                out.push(AttributeInfo {
                    name,
                    args,
                    line: a.span.line,
                    strict: self.strict_types,
                    source,
                    class_cache: crate::class::AttrClassCache::default(),
                });
            }
        }
        Ok(out)
    }

    /// The attributes of `groups` by name only, with the argument-list
    /// errors of [`DeclMeta::attributes_at`] and none of its compiling:
    /// what [`DeclMeta::validate_attributes`] reads, for a declaration
    /// whose attributes are compiled later than C validates them (a
    /// constructor's parameters, which C compiles in order, each before
    /// the property it promotes).
    pub(crate) fn attribute_heads(
        &self,
        groups: &ast::Attributes,
        decl_line: u32,
    ) -> CResult<Vec<AttributeInfo>> {
        let mut out = Vec::new();
        for g in groups {
            for a in &g.attributes {
                if let Some(al) = &a.args {
                    if al.is_partial() {
                        return self.err("Cannot create Closure as attribute argument", decl_line);
                    }
                    let mut named: Vec<&[u8]> = Vec::new();
                    for arg in &al.args {
                        match &arg.kind {
                            ast::ArgKind::Positional(e) => {
                                if !named.is_empty() {
                                    return self.err(
                                        "Cannot use positional argument after named argument",
                                        decl_line,
                                    );
                                }
                                self.check_const_expr(e, true)?;
                            }
                            ast::ArgKind::Named { name, value } => {
                                if named.contains(&&name.name[..]) {
                                    return self.err(
                                        format!(
                                            "Duplicate named parameter ${}",
                                            name.as_str_lossy()
                                        ),
                                        decl_line,
                                    );
                                }
                                named.push(&name.name[..]);
                                self.check_const_expr(value, true)?;
                            }
                            ast::ArgKind::Unpack(_) => {
                                return self.err(
                                    "Cannot use unpacking in attribute argument list",
                                    decl_line,
                                );
                            }
                            _ => {}
                        }
                    }
                }
                out.push(AttributeInfo {
                    name: ZStr::from(self.resolve_class_name(&a.name)),
                    args: Vec::new(),
                    line: a.span.line,
                    strict: self.strict_types,
                    source: None,
                    class_cache: crate::class::AttrClassCache::default(),
                });
            }
        }
        Ok(out)
    }

    /// Compiles a constant expression directly to a [`ConstExpr`] using
    /// [`Self::try_fold`] and C's ops ([`crate::zend_compile::ZendCompile::compile_const_expr`]),
    /// including closures inside constant expressions — zero legacy `Op` emission.
    pub(crate) fn const_expr_zend(&mut self, e: &Expr) -> CResult<ConstExpr> {
        if let Some(v) = self.try_fold(e) {
            let v = match v.into_owned() {
                Owned::Str(s) => Value::Str(s.into_interned()),
                Owned::Array(mut a) => {
                    intern_array_strings(&mut a);
                    Value::Array(a)
                }
                other => Value::from(other),
            };
            let v = if crate::zend_opcode::persist_immutable_literals_active() {
                crate::zend_opcode::persist_const_value(v)
            } else {
                v
            };
            return Ok(ConstExpr::Value(v));
        }
        let (fn_name, method_const) = self.const_expr_magic_names();
        let pairs = |m: &FxMap<Vec<u8>, Vec<u8>>| -> Rc<Vec<(Vec<u8>, Vec<u8>)>> {
            Rc::new(m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        };
        let ns = crate::zend_compile::NsCtx {
            current: (!self.namespace.is_empty()).then(|| self.namespace.clone()),
            imports: pairs(&self.class_uses),
            imports_function: pairs(&self.fn_uses),
            imports_const: pairs(&self.const_uses),
        };
        let class = self.classes.last().map(|c| (c.name.clone(), c.is_trait));
        let in_closure = self.closure_depth > 0;
        let prop_name = self.hook_prop.as_deref().map(ZStr::from);
        let attr_owner = self.attr_owner.clone();
        crate::zend_compile::reset_unsupported();
        let mut c = match crate::zend_compile::ZendCompile::compile_const_expr_standalone(
            e,
            ns,
            self.filename.clone(),
            class,
            self.strict_types,
            in_closure,
            prop_name,
            fn_name,
            method_const,
            attr_owner,
        ) {
            Ok(c) => c,
            Err(crate::zend_compile::CompileFail::Error(err)) => return Err(err),
            Err(crate::zend_compile::CompileFail::Unsupported) => {
                crate::include::zend_ops_log(&format!(
                    "{}\tconstexpr\tline {}\tsite {}\t{}",
                    self.filename.to_string_lossy(),
                    crate::zend_compile::unsupported_line().max(e.span.line),
                    crate::zend_compile::unsupported_site(),
                    crate::zend_compile::unsupported_what(),
                ));
                return self.err(
                    "Constant expression contains unsupported operations",
                    e.span.line,
                );
            }
        };
        let rec = c.take_record();
        let mut nested = Vec::new();
        let Some(mut oa) = crate::zend_execute::build_op_array(c, &self.filename, &mut nested)
        else {
            return self.err("Constant expression op array build failed", e.span.line);
        };
        let decls = if !rec.functions.is_empty() || !rec.classes.is_empty() {
            let built = crate::decl_builder::build_const_expr_decls(e, self, &rec)?;
            let table = built.table;
            for (key, f) in nested {
                if let Some(idx) = crate::zend_compile::closure_key_index(&key) {
                    crate::zend_execute::attach_closure_body(Some(&table), idx, f);
                }
            }
            oa.decls = Some(table.clone());
            table
        } else {
            crate::func::Handle::new(DeclTable::default())
        };
        let code = Code::new(OpArray {
            filename: self.filename.clone(),
            decls,
            ..Default::default()
        });
        let _ = code.zend.set(oa);
        Ok(ConstExpr::Code(code))
    }

    pub(crate) fn const_expr_magic_names(&self) -> (ZStr, ZStr) {
        let f = self
            .active_fn
            .iter()
            .rev()
            .find(|f| f.kind != FnKind::ConstExpr);
        let in_class_body = !self.in_param_default && self.classes.last().is_some();
        match f.map(|f| (f.kind, f)) {
            Some((FnKind::Method, f)) => {
                let m = f.method_name.clone();
                let full = match self.classes.last() {
                    Some(c) if !in_class_body => {
                        let mut v = c.name.as_bytes().to_vec();
                        v.extend_from_slice(b"::");
                        v.extend_from_slice(m.as_bytes());
                        ZStr::from(v)
                    }
                    _ => ZStr::empty(),
                };
                (m, full)
            }
            Some((FnKind::Function | FnKind::Closure, f)) => {
                let n = f.func_name.clone();
                let m = if in_class_body {
                    ZStr::empty()
                } else {
                    n.clone()
                };
                (n, m)
            }
            _ => (ZStr::empty(), ZStr::empty()),
        }
    }

    /// Metadata-only method/hook host builder (zero [`super::FnCtx`], zero
    /// [`crate::opcode::Op`]): validates attributes, parameters, defaults,
    /// return type, and flags, returning a `UserFunction` whose `code` is
    /// an empty placeholder awaiting C-ops attachment.
    #[allow(clippy::too_many_lines)]
    pub(crate) fn build_method_host_meta(
        &mut self,
        spec: &super::decl::BodySpec<'_>,
    ) -> CResult<UserFunction> {
        let saved_hook = if spec.kind != FnKind::Method || !spec.name.as_bytes().starts_with(b"$") {
            self.hook_prop.take()
        } else {
            None
        };
        let owner = match spec.kind {
            _ if spec.attributes.is_empty() => None,
            FnKind::Function => Some(format!("{}()", spec.name)),
            FnKind::Method => self
                .current_class()
                .map(|c| format!("{}::{}()", c.name, spec.method_name)),
            _ => None,
        };
        let saved_owner = std::mem::replace(&mut self.attr_owner, owner);
        let attributes = self.attributes_at(spec.attributes, Some(spec.line_start));
        self.attr_owner = saved_owner;
        let attributes = attributes?;
        let tgt = if spec.kind == FnKind::Method {
            super::attrs::target::METHOD
        } else {
            super::attrs::target::FUNCTION
        };
        let in_hook = self.hook_prop.is_some();
        self.validate_attributes(&attributes, tgt, 0, None, in_hook, spec.line_start)?;
        let has = |n: &[u8]| attributes.iter().any(|a| a.name.eq_ignore_ascii_case(n));
        if has(b"NoDiscard") && !in_hook {
            let what = if self.current_class().is_some() {
                "method"
            } else {
                "function"
            };
            if let Some(rt) = spec.return_type {
                let line = spec.line_start;
                if matches!(&rt.kind, ast::TypeKind::Named(n) if n.name.eq_ignore_ascii_case(b"void"))
                {
                    return self.err(
                        format!("A void {what} does not return a value, but #[\\NoDiscard] requires a return value"),
                        line,
                    );
                }
                if matches!(&rt.kind, ast::TypeKind::Named(n) if n.name.eq_ignore_ascii_case(b"never"))
                {
                    return self.err(
                        format!("A never returning {what} does not return a value, but #[\\NoDiscard] requires a return value"),
                        line,
                    );
                }
            }
        }

        self.active_fn.push(ActiveFn {
            kind: spec.kind,
            func_name: spec.name.clone(),
            method_name: spec.method_name.clone(),
        });
        let r = self.validate_params_and_return_meta(spec);
        self.active_fn.pop();
        let (params, required, return_type) = r?;

        let code = Code::new(OpArray {
            cv_names: params.iter().map(|p| p.name.clone()).collect(),
            filename: self.filename.clone(),
            ..Default::default()
        });
        let mut fl = 0;
        if spec.kind == FnKind::Closure {
            fl |= flags::CLOSURE;
        }
        if spec.is_generator {
            fl |= flags::GENERATOR;
        }
        if spec.by_ref {
            fl |= flags::RETURN_REF;
        }
        if spec.is_static {
            fl |= flags::STATIC;
        }
        if params.last().is_some_and(|p: &ParamInfo| p.variadic) {
            fl |= flags::VARIADIC;
        }
        if !spec.has_body {
            fl |= flags::NO_BODY;
        }
        if attributes
            .iter()
            .any(|a| a.name.eq_ignore_ascii_case(b"Deprecated"))
        {
            fl |= flags::DEPRECATED;
        }
        if attributes
            .iter()
            .any(|a| a.name.eq_ignore_ascii_case(b"NoDiscard"))
            && !in_hook
        {
            fl |= flags::NODISCARD;
        }
        if saved_hook.is_some() {
            self.hook_prop = saved_hook;
        }
        Ok(UserFunction {
            name: spec.name.clone(),
            params: params.into(),
            required,
            return_type: return_type.map(crate::few::One::new),
            flags: fl,
            code,
            line_start: spec.line_start,
            line_end: spec.line_end,
            held_by: std::cell::Cell::default(),
            doc_comment: spec.doc_comment.map(|d| ZStr::from(d.as_slice())),
            own_statics: crate::func::Statics::default(),
            uses: crate::few::Few::default(),
            class_name: self.current_class().map(|c| c.name.clone()),
            attributes: attributes.into(),
            hook_prop: None,
            call_shape: crate::func::CallShape::default(),
        })
    }

    #[allow(clippy::too_many_lines)]
    fn validate_params_and_return_meta(
        &mut self,
        spec: &super::decl::BodySpec<'_>,
    ) -> CResult<(Vec<ParamInfo>, u32, Option<crate::types::TypeDecl>)> {
        let mut params = Vec::with_capacity(spec.params.len());
        let mut required = 0u32;
        for (i, p) in spec.params.iter().enumerate() {
            if p.default.is_none() && !p.variadic {
                required = u32::try_from(i + 1).unwrap_or(0);
            }
        }
        for (i, p) in spec.params.iter().enumerate() {
            if *p.name.name == *b"this" {
                return self.err("Cannot use $this as parameter", p.span.line);
            }
            if params
                .iter()
                .any(|q: &ParamInfo| q.name.as_bytes() == p.name.name.as_ref())
            {
                return self.err(
                    format!("Redefinition of parameter ${}", p.name.as_str_lossy()),
                    p.span.line,
                );
            }
            if is_superglobal_or_globals(&p.name.name) && *p.name.name != *b"GLOBALS" {
                return self.err(
                    format!(
                        "Cannot re-assign auto-global variable ${}",
                        p.name.as_str_lossy()
                    ),
                    p.span.line,
                );
            }
            let mut ty = match &p.ty {
                Some(t) => Some(self.resolve_type(t)?),
                None => None,
            };
            let saved_subst = std::mem::replace(&mut self.no_const_subst, true);
            let folded_default = p.default.as_ref().and_then(|d| self.try_fold(d));
            self.no_const_subst = saved_subst;
            let mut forced = false;
            if let (Some(t), Some(true)) = (&mut ty, folded_default.as_ref().map(Value::is_null)) {
                if p.modifiers.is_empty() && p.hooks.is_none() && !t.allows_null() && !t.is_mixed()
                {
                    if t.mask & mask::VOID != 0 {
                        return self.err("Void can only be used as a standalone type", p.span.line);
                    }
                    if t.mask & mask::NEVER != 0 {
                        return self
                            .err("never can only be used as a standalone type", p.span.line);
                    }
                    t.mask |= mask::NULL;
                    forced = true;
                    self.warnings.push((
                        8192,
                        format!(
                            "{}(): Implicitly marking parameter ${} as nullable is deprecated, the explicit nullable type must be used instead",
                            self.fn_display_name(),
                            p.name.as_str_lossy()
                        ),
                        p.span.line,
                    ));
                }
            }
            if let Some(t) = &ty {
                if t.mask & mask::VOID != 0 {
                    return self.err("void cannot be used as a parameter type", p.span.line);
                }
                if t.mask & mask::NEVER != 0 {
                    return self.err("never cannot be used as a parameter type", p.span.line);
                }
                if let Some(value) = &folded_default {
                    if !t.accepts_default(value) {
                        return self.err(
                            format!(
                                "Cannot use {} as default value for parameter ${} of type {}",
                                value.type_name(),
                                p.name.as_str_lossy(),
                                t.to_php_string()
                            ),
                            p.span.line,
                        );
                    }
                }
            }
            if p.variadic && p.default.is_some() {
                return self.err(
                    "Variadic parameter cannot have a default value",
                    p.span.line,
                );
            }
            let promote = if p.modifiers.is_empty() && p.hooks.is_none() {
                0
            } else {
                if !spec.is_ctor {
                    return self.err(
                        "Cannot declare promoted property outside a constructor",
                        p.span.line,
                    );
                }
                if p.variadic {
                    return self.err("Cannot declare variadic promoted property", p.span.line);
                }
                super::decl::modifiers_to_flags(p.modifiers)
            };
            let param_line = super::attrs::param_line(p);
            let mut attrs = self.attributes_at(&p.attributes, Some(param_line))?;
            let promoted_tgt = if promote == 0 {
                0
            } else {
                super::attrs::target::PROPERTY
            };
            self.validate_attributes(
                &attrs,
                super::attrs::target::PARAMETER,
                promoted_tgt,
                None,
                false,
                param_line,
            )?;
            if promoted_tgt != 0 {
                super::attrs::retain_promoted(
                    &mut attrs,
                    super::attrs::target::PARAMETER,
                    promoted_tgt,
                );
            }
            if p.default.is_some() && !forced && u32::try_from(i).is_ok_and(|idx| idx < required) {
                let later = (required as usize)
                    .checked_sub(1)
                    .and_then(|r| spec.params.get(r))
                    .map(|q| q.name.as_str_lossy().into_owned())
                    .unwrap_or_default();
                self.warnings.push((
                    8192,
                    format!(
                        "{}(): Optional parameter ${} declared before required parameter ${later} is implicitly treated as a required parameter",
                        self.fn_display_name(),
                        p.name.as_str_lossy()
                    ),
                    p.span.line,
                ));
            }
            let default_expr = match &p.default {
                Some(d) => {
                    self.check_const_expr(d, true)?;
                    let saved_subst = std::mem::replace(&mut self.no_const_subst, true);
                    let saved_pd = std::mem::replace(&mut self.in_param_default, true);
                    let r = self.const_expr_zend(d);
                    self.in_param_default = saved_pd;
                    self.no_const_subst = saved_subst;
                    Some(r?)
                }
                None => None,
            };
            params.push(ParamInfo {
                name: ZStr::from(p.name.name.as_ref()),
                by_ref: p.by_ref,
                variadic: p.variadic,
                ty,
                has_default: p.default.is_some(),
                default_text: p.default.as_ref().map(|d| self.const_expr_text(d).into()),
                promote,
                sensitive: attrs
                    .iter()
                    .any(|a| a.name.eq_ignore_ascii_case(b"SensitiveParameter")),
                default_expr: default_expr.map(crate::few::One::new),
                doc_comment: p.doc_comment.as_deref().map(ZStr::from),
                attributes: attrs.into(),
            });
        }
        let return_type = match spec.return_type {
            Some(t) => Some(self.resolve_type(t)?),
            None => None,
        };
        if let Some(rt) = &return_type {
            if spec.by_ref && rt.is_void() {
                self.warnings.push((
                    8192,
                    format!(
                        "{}(): Returning by reference from a void function is deprecated",
                        self.fn_display_name()
                    ),
                    spec.line_start,
                ));
            }
            if spec.is_generator {
                let ok = rt.mask & (mask::OBJECT | mask::ITERABLE) != 0
                    || rt.is_mixed()
                    || rt.classes.iter().any(|c| {
                        let l = c.to_ascii_lowercase();
                        matches!(l.as_bytes(), b"traversable" | b"iterator" | b"generator")
                    });
                if !ok {
                    return self.err(
                        format!(
                            "Generator return type must be a supertype of Generator, {} given",
                            rt.to_php_string()
                        ),
                        spec.return_type.map_or(spec.line_start, |t| t.span.line),
                    );
                }
            }
        }
        Ok((params, required, return_type))
    }
}
