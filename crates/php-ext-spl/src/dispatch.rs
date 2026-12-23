// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Generic registration of the SPL classes from
//! [`php_spl::classes::class_table`] and the single native method handler
//! that routes every call to [`php_spl::call_method`].

use crate::host::{rt_throw, spl_state_of, VmHost};
use php_runtime::{Kind, Owned};
use php_runtime::{Obj, Value, ZStr};
use php_spl::classes::{ClassDef, ClassKind, MethodDef, MethodFlags};
use php_vm::ext::{acc, class_flags, Args, ClassBuilder, VmResult};
use php_vm::func::Func;
use php_vm::{Throw, Vm};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ops::BitOr;
use std::rc::Rc;
use std::sync::OnceLock;

/// What a registered native method stands for.
#[derive(Debug, Clone, Copy)]
struct Target {
    /// The declaring SPL class.
    class: &'static str,
    /// The method declaration.
    def: &'static MethodDef,
    /// Whether the method is `#[\Deprecated]`.
    deprecated: bool,
    /// Whether it is answered from the object's state alone.
    quick: Option<php_spl::QuickRead>,
}

/// A map keyed by `Builtin` addresses (no protection against chosen keys
/// is needed: the keys are the VM's own pointers).
type PtrMap<V> = HashMap<usize, V, rustc_hash::FxBuildHasher>;

thread_local! {
    /// Native method handlers, keyed by the address of their `Builtin`.
    static METHODS: RefCell<PtrMap<Target>> = RefCell::new(PtrMap::default());
    /// The entry of [`METHODS`] found last: `(key, target)`.
    static LAST_METHOD: Cell<(usize, Option<Target>)> = const { Cell::new((0, None)) };
}

/// The SPL class table, indexed once per process: the stub signature of
/// every method (the class builder needs `&'static str` signatures), by
/// class position in [`php_spl::classes::class_table`] and method position
/// in [`ClassDef::methods`], and each class's position by name.
struct Tables {
    sigs: Vec<Vec<String>>,
    by_name: HashMap<&'static str, usize>,
}

fn tables() -> &'static Tables {
    static TABLES: OnceLock<Tables> = OnceLock::new();
    TABLES.get_or_init(|| {
        let table = php_spl::classes::class_table();
        Tables {
            sigs: table
                .iter()
                .map(|c| c.methods.iter().map(signature).collect())
                .collect(),
            by_name: table.iter().enumerate().map(|(i, c)| (c.name, i)).collect(),
        }
    })
}

/// The SPL class declaration named `name` (canonical spelling first, then
/// any case).
fn spl_class(name: &str) -> Option<&'static ClassDef> {
    match tables().by_name.get(name) {
        Some(&i) => php_spl::classes::class_table().get(i),
        None => php_spl::classes::find_class(name),
    }
}

/// Whether `c` is the SPL class `ancestor` or extends it, as
/// [`php_spl::classes::is_subclass_of`] answers for a class `ancestor`:
/// interfaces never lead to a class, and an `extends` chain that leaves
/// the SPL table (into the exception hierarchy) never comes back to it.
fn extends_spl(c: &'static ClassDef, ancestor: &str) -> bool {
    std::iter::successors(Some(c), |d| d.parent.and_then(spl_class))
        .any(|d| d.name.eq_ignore_ascii_case(ancestor))
}

/// Renders a value as a literal the VM's stub parser understands.
fn literal(v: &Value) -> Option<String> {
    Some(match v.kind() {
        Kind::Undef | Kind::Null => "null".to_string(),
        Kind::Bool(b) => b.to_string(),
        Kind::Int(i) => i.to_string(),
        Kind::Float(f) => {
            let s = format!("{f:?}");
            if s.contains('.') || s.contains('e') {
                s
            } else {
                format!("{s}.0")
            }
        }
        Kind::Str(s) => {
            let t = s.to_string_lossy();
            if t.contains('\'') || t.contains('\n') || t.contains('\t') {
                return None;
            }
            format!("'{}'", t.replace('\\', "\\\\"))
        }
        Kind::Array(a) if a.is_empty() => "[]".to_string(),
        _ => return None,
    })
}

/// Evaluates a stub default (`null`, `0`, `"r"`, `self::X | Y::Z`,
/// `2 * 1024 * 1024`, `PHP_INT_MAX`, ...).
#[must_use]
pub fn eval_default(src: &str, class: &str) -> Option<Value> {
    let s = src.trim();
    for (sep, op) in [
        ('|', i64::bitor as fn(i64, i64) -> i64),
        ('*', i64::saturating_mul),
    ] {
        if let Some((lhs, rhs)) = s.split_once(sep) {
            return match (
                eval_default(lhs, class)?.as_int(),
                eval_default(rhs, class)?.as_int(),
            ) {
                (Some(lhs), Some(rhs)) => Some(Value::Int(op(lhs, rhs))),
                _ => None,
            };
        }
    }
    let is = |name: &str| s.eq_ignore_ascii_case(name);
    if is("null") {
        return Some(Value::Null);
    }
    if is("true") || is("false") {
        return Some(Value::Bool(is("true")));
    }
    if s == "[]" {
        return Some(Value::empty_array());
    }
    if is("php_int_max") {
        return Some(Value::Int(i64::MAX));
    }
    if is("sort_regular") || is("count_normal") {
        return Some(Value::Int(0));
    }
    if is("preg_split_no_empty") {
        return Some(Value::Int(1));
    }
    if let Ok(i) = s.parse::<i64>() {
        return Some(Value::Int(i));
    }
    if let Ok(f) = s.parse::<f64>() {
        return Some(Value::Float(f));
    }
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        let inner = &s[1..s.len() - 1];
        let mut out = Vec::new();
        let mut it = inner.bytes().peekable();
        while let Some(c) = it.next() {
            if c == b'\\' {
                match it.next() {
                    Some(b'n') => out.push(b'\n'),
                    Some(b't') => out.push(b'\t'),
                    Some(b'0') => out.push(0),
                    Some(o) => out.push(o),
                    None => out.push(b'\\'),
                }
            } else {
                out.push(c);
            }
        }
        return Some(Value::Str(ZStr::from(out)));
    }
    if let Some((cls, name)) = s.split_once("::") {
        let cls = if cls.eq_ignore_ascii_case("self") || cls.eq_ignore_ascii_case("static") {
            class
        } else {
            cls
        };
        return php_spl::classes::constant(cls, name).map(Value::Int);
    }
    None
}

/// A stub default that goes into the signature as the stub has it, which
/// is how reflection and the "must be compatible" diagnostics show it: a
/// class's name (`SplFileObject::class`) and a plain double-quoted string
/// (`"r"`). `php-spl` applies either itself when the argument is omitted.
fn stub_text(def: &str) -> Option<String> {
    let t = def.trim();
    if let Some(class) = t.strip_suffix("::class") {
        let named = !class.is_empty()
            && class
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'\\');
        return named.then(|| t.to_string());
    }
    // An integer product (`2 * 1024 * 1024`): the VM evaluates it.
    if t.contains('*')
        && t.split('*').all(|f| {
            let f = f.trim();
            !f.is_empty() && f.bytes().all(|c| c.is_ascii_digit())
        })
    {
        return Some(t.to_string());
    }
    let inner = t.strip_prefix('"')?.strip_suffix('"')?;
    // The VM reads the stub escapes itself (`"\""`, `"\\"`, `"\n"`); a
    // bare quote or `$` would end or interpolate the literal.
    let mut escaped = false;
    for c in inner.bytes() {
        match c {
            _ if escaped => escaped = false,
            b'\\' => escaped = true,
            b'"' | b'$' => return None,
            _ => {}
        }
    }
    (!escaped).then(|| t.to_string())
}

/// A stub default made of constants (`SORT_REGULAR`,
/// `RegexIterator::MATCH`, `A::X | A::Y`), as `gen_stub` writes it into the
/// arginfo and reflection shows it (`|` with a space on either side); the
/// VM looks the names up where it needs the value. `None` for anything
/// else (a literal, `X::class`, `true`/`false`/`null`).
fn constant_text(def: &str) -> Option<String> {
    let parts: Vec<&str> = def.split('|').map(str::trim).collect();
    let constant = |p: &str| {
        let name = |n: &str| {
            n.bytes()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == b'_')
                && n.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'\\')
        };
        match p.split_once("::") {
            Some((class, c)) => name(class) && name(c) && !c.eq_ignore_ascii_case("class"),
            None => {
                name(p)
                    && !["true", "false", "null"]
                        .iter()
                        .any(|k| p.eq_ignore_ascii_case(k))
            }
        }
    };
    parts.iter().all(|p| constant(p)).then(|| parts.join(" | "))
}

/// Whether a declared parameter type is left to `php-spl`'s own checks.
fn loose_type(method: &str, ty: &str) -> bool {
    method.eq_ignore_ascii_case("__construct")
        || ty.contains("callable")
        || matches!(ty, "array|object" | "object|array")
}

/// The VM stub signature of a method.
fn signature(d: &MethodDef) -> String {
    // Room for the usual text, so it does not regrow on each push.
    let mut s = String::with_capacity(d.name.len() + 24 + d.params.len() * 24);
    s.push_str(d.name);
    s.push('(');
    for (i, p) in d.params.iter().enumerate() {
        if i > 0 {
            s.push_str(", ");
        }
        // Some parameters are checked by `php-spl` itself, which produces
        // the exact `zend_parse_parameters` messages: callables ("must be
        // a valid callback, ..."), `array|object` ("must be of type
        // array, ...") and constructor arguments. Their types are arginfo
        // only (`@unchecked`): Reflection and inheritance checks see them,
        // the VM does not enforce them.
        if let Some(t) = p.ty {
            if loose_type(d.name, t) {
                s.push_str("@unchecked ");
            }
            // `gen_stub.php` declares `iterable` as `Traversable|array`
            // in arginfo (`ZEND_ARG_OBJ_TYPE_MASK`), as Reflection shows.
            s.push_str(match t {
                "iterable" => "Traversable|array",
                "?iterable" => "Traversable|array|null",
                t => t,
            });
            s.push(' ');
        }
        if p.by_ref {
            s.push('&');
        }
        if p.variadic {
            s.push_str("...");
        }
        s.push('$');
        s.push_str(p.name);
        if let Some(def) = p.default {
            s.push_str(" = ");
            match stub_text(def)
                .or_else(|| constant_text(def))
                .or_else(|| eval_default(def, "").as_ref().and_then(literal))
            {
                Some(l) => s.push_str(&l),
                None => s.push_str("UNKNOWN"),
            }
        }
    }
    s.push(')');
    if let Some(r) = d.return_type {
        s.push_str(": ");
        s.push_str(r);
    }
    s
}

fn method_flags(d: &MethodDef) -> u32 {
    let mut f = 0;
    if d.flags & MethodFlags::STATIC != 0 {
        f |= acc::STATIC;
    }
    if d.flags & MethodFlags::FINAL != 0 {
        f |= acc::FINAL;
    }
    if d.flags & MethodFlags::PROTECTED != 0 {
        f |= acc::PROTECTED;
    } else if d.flags & MethodFlags::PRIVATE != 0 {
        f |= acc::PRIVATE;
    } else {
        f |= acc::PUBLIC;
    }
    f
}

/// Classes whose handlers have no `clone_obj` (dual iterators, recursive
/// iterators, `SplFileObject`, `GlobIterator`).
fn uncloneable(c: &'static ClassDef) -> bool {
    matches!(
        c.name,
        "GlobIterator" | "SplFileObject" | "SplTempFileObject" | "RecursiveIteratorIterator"
    ) || extends_spl(c, "IteratorIterator")
        || extends_spl(c, "RecursiveIteratorIterator")
}

/// Classes whose objects own a directory or file stream, closed by their
/// `dtor_obj` (`spl_filesystem_object_destroy_object`).
fn owns_stream(c: &'static ClassDef) -> bool {
    extends_spl(c, "DirectoryIterator") || extends_spl(c, "SplFileObject")
}

/// Registers one SPL class or interface; `idx` is its position in
/// [`php_spl::classes::class_table`].
fn register_class(vm: &mut Vm, idx: usize, c: &'static ClassDef) {
    let sigs = tables().sigs.get(idx).map_or(&[][..], Vec::as_slice);
    let mut b = ClassBuilder::new(c.name);
    match c.kind {
        ClassKind::Interface => b = b.flags(class_flags::INTERFACE),
        ClassKind::Abstract => b = b.flags(class_flags::ABSTRACT),
        ClassKind::Class => {}
    }
    if c.is_final {
        b = b.flags(class_flags::FINAL);
    }
    if c.name == "SplFileInfo" {
        b = b.flags(class_flags::NOT_SERIALIZABLE);
    }
    if uncloneable(c) {
        b = b.flags(class_flags::NO_CLONE);
    }
    if let Some(p) = c.parent {
        b = b.extends(vm, p);
    }
    b = b.implements(vm, c.interfaces);
    for (n, v) in c.constants {
        b = b.constant(n, Value::Int(*v));
    }
    for p in c.properties {
        let def = p.default.and_then(|d| eval_default(d, c.name));
        b = b.prop(p.name, acc::PUBLIC, p.ty, def);
    }
    for (d, sig) in c.methods.iter().zip(sigs) {
        let fl = method_flags(d);
        if c.kind == ClassKind::Interface || d.flags & MethodFlags::ABSTRACT != 0 {
            b = b.abstract_method(sig, fl);
        } else {
            b = b.method(sig, fl, method_handler);
        }
    }
    if c.kind != ClassKind::Interface {
        let mut hooks = if owns_stream(c) {
            crate::hooks::filesystem_class_hooks()
        } else {
            crate::hooks::class_hooks()
        };
        if matches!(c.name, "IteratorIterator" | "RecursiveIteratorIterator") {
            hooks.forward_methods_to = Some(forward_methods_to);
        }
        if owns_stream(c) || extends_spl(c, "RecursiveIteratorIterator") {
            crate::hooks::add_method_check(&mut hooks);
        }
        b = b.hooks(hooks);
    }
    if matches!(c.name, "IteratorIterator" | "RecursiveIteratorIterator") {
        // `spl_dual_it_get_method` / `spl_recursive_it_get_method` forward
        // calls of unknown methods to the inner iterator; the VM has no
        // `get_method` hook, so this is modelled with `__call`.
        b = b.method("__call(...$arguments)", acc::PUBLIC, forward_call);
    }
    let cls = b.register(vm);
    METHODS.with(|m| {
        let mut m = m.borrow_mut();
        m.reserve(c.methods.len());
        for d in c.methods {
            let lc = d.name.to_ascii_lowercase();
            if let Some(meth) = cls.methods.get(lc.as_bytes()) {
                if let Func::Builtin(bi) = &meth.func {
                    m.insert(
                        Rc::as_ptr(bi) as usize,
                        Target {
                            class: c.name,
                            def: d,
                            deprecated: d.deprecated.is_some(),
                            quick: php_spl::quick_reader(c.name, d.name),
                        },
                    );
                }
            }
        }
    });
}

/// Registers every SPL class the VM does not provide yet, parents and
/// interfaces first. Returns the names of the classes that were already
/// registered (by the VM or another extension).
pub fn register_classes(vm: &mut Vm) -> Vec<&'static str> {
    crate::hooks::register_gc();
    let mut skipped = Vec::new();
    let mut pending: Vec<(usize, &'static ClassDef)> = Vec::new();
    for (idx, c) in php_spl::classes::class_table().iter().enumerate() {
        if vm.find_class(c.name.as_bytes()).is_some() {
            skipped.push(c.name);
        } else {
            pending.push((idx, c));
        }
    }
    while !pending.is_empty() {
        let before = pending.len();
        let mut rest = Vec::new();
        for (idx, c) in pending {
            let ready = c
                .parent
                .iter()
                .chain(c.interfaces.iter())
                .all(|n| vm.find_class(n.as_bytes()).is_some());
            if ready {
                register_class(vm, idx, c);
            } else {
                rest.push((idx, c));
            }
        }
        pending = rest;
        if pending.len() == before {
            // Unresolvable dependencies: register anyway.
            for (idx, c) in pending.drain(..) {
                register_class(vm, idx, c);
            }
        }
    }
    skipped
}

/// The arguments as `php-spl` expects them: only the passed ones, with
/// parameters skipped by named arguments filled with their defaults.
fn collect_args(args: &Args, target: Target) -> Vec<Value> {
    let variadic = target.def.params.last().is_some_and(|p| p.variadic);
    let count = if variadic {
        args.values.len()
    } else {
        args.passed.iter().rposition(|&p| p).map_or(0, |i| i + 1)
    };
    (0..count)
        .map(|i| {
            let value = args.values.get(i).cloned().unwrap_or_default();
            if args.passed.get(i).copied().unwrap_or(true) {
                return value;
            }
            target
                .def
                .params
                .get(i)
                .and_then(|p| p.default)
                .and_then(|d| eval_default(d, target.class))
                .unwrap_or(value)
        })
        .collect()
}

/// `spl_array_method`: the `ArrayObject`/`ArrayIterator` sort methods
/// call the array function of the same name, which may be disabled.
fn disabled_sort(vm: &mut Vm, t: Target) -> Option<Throw> {
    const SORTS: &[&str] = &[
        "asort",
        "ksort",
        "uasort",
        "uksort",
        "natsort",
        "natcasesort",
    ];
    if !matches!(t.class, "ArrayObject" | "ArrayIterator") {
        return None;
    }
    let name = SORTS.iter().find(|s| s.eq_ignore_ascii_case(t.def.name))?;
    let list = vm.ini_string("disable_functions")?;
    let disabled = list
        .split(|&b| b == b',' || b == b' ')
        .any(|f| f.eq_ignore_ascii_case(name.as_bytes()));
    disabled.then(|| {
        vm.throw(
            "Error",
            &format!("Cannot call method {name} when function {name} is disabled"),
        )
    })
}

/// `new IteratorIterator($aggregate, 'Class')`: `spl_dual_it_construct`
/// calls the *named* class's `getIterator()` (`zend_call_method` with an
/// explicit scope), which `php-spl` cannot express through
/// `SplHost::call_method` (normal dispatch would re-enter a subclass
/// override that wraps `$this` again). Resolves the aggregate here and
/// hands `php-spl` the resulting iterator.
fn downcast_aggregate(vm: &mut Vm, args: &mut Vec<Value>) -> VmResult<()> {
    let (Some(o), Some(cn)) = (
        args.first().and_then(|v| v.deref().try_into_obj().ok()),
        args.get(1).and_then(|v| v.deref().try_into_str().ok()),
    ) else {
        return Ok(());
    };
    let ocls = php_vm::object::class_of(&o).clone();
    if ocls.instance_of_name(b"iterator") || !ocls.instance_of_name(b"iteratoraggregate") {
        return Ok(());
    }
    let Some(named) = vm.find_class(cn.as_bytes()) else {
        return Ok(());
    };
    if !named.instance_of_name(b"traversable") || !ocls.instance_of_name(named.lc_name.as_bytes()) {
        // php-spl reports the downcast error.
        return Ok(());
    }
    let Some(m) = named.find_method(b"getiterator") else {
        return Ok(());
    };
    let decl = m.scope();
    if Rc::ptr_eq(
        &decl,
        &ocls
            .find_method(b"getiterator")
            .map_or_else(|| decl.clone(), |x| x.scope()),
    ) {
        // No override between the object's class and the named class.
        return Ok(());
    }
    let callable = Value::Array(php_runtime::ZArray::from_values(vec![
        Value::Object(o),
        Value::Str(ZStr::from(format!(
            "{}::getIterator",
            decl.name.to_string_lossy()
        ))),
    ]));
    let it = vm.call_value(&callable, Vec::new())?;
    match it.deref().into_owned() {
        Owned::Object(i) if php_vm::object::class_of(&i).instance_of_name(b"traversable") => {
            args.truncate(1);
            args[0] = Value::Object(i);
            Ok(())
        }
        _ => Err(vm.throw(
            "LogicException",
            &format!(
                "{}::getIterator() must return an object that implements Traversable",
                named.name.to_string_lossy()
            ),
        )),
    }
}

/// Checks the VM's real native call stack limit (`zend_call_stack_overflowed`)
/// before entering an SPL method that may recurse natively (e.g. an
/// `AppendIterator` appended to itself).
fn check_stack(vm: &mut Vm) -> VmResult<()> {
    if vm.native_stack_exhausted() {
        return Err(vm.stack_size_error());
    }
    Ok(())
}

/// Resolves the [`Target`] of a native SPL method on cache miss by looking up
/// `(declaring_class, method_name)` in [`tables`].
fn resolve_target(vm: &Vm, a: &Args, f: &php_vm::func::Builtin) -> Option<Target> {
    let method_name = std::str::from_utf8(f.name.as_bytes()).ok()?;
    let scope = vm
        .top_zend_builtin_scope()
        .or_else(|| vm.frames.last().and_then(|fr| fr.scope().cloned()))
        .or_else(|| a.called.clone())
        .or_else(|| a.this.as_ref().map(|o| php_vm::object::class_of(o).clone()))?;
    let mut cur = Some(scope);
    while let Some(cls) = cur {
        if let Ok(cls_name) = std::str::from_utf8(cls.name.as_bytes()) {
            if let Some(c) = spl_class(cls_name) {
                if let Some(d) = c
                    .methods
                    .iter()
                    .find(|d| d.name.eq_ignore_ascii_case(method_name))
                {
                    return Some(Target {
                        class: c.name,
                        def: d,
                        deprecated: d.deprecated.is_some(),
                        quick: php_spl::quick_reader(c.name, d.name),
                    });
                }
            }
        }
        cur = cls.parent.clone();
    }
    None
}

/// The native handler of every SPL method.
/// The [`php_spl::QuickRead`] answer of target `t` called with `a`, if it
/// has one: no argument passed (defaults filled in are not), and the
/// object's state answers.
fn quick_read(t: Target, a: &Args) -> Option<Value> {
    let q = t.quick?;
    if !a.values.is_empty() && (a.passed.len() != a.values.len() || a.passed.iter().any(|&p| p)) {
        return None;
    }
    let st = spl_state_of(a.this.as_ref()?)?;
    php_spl::quick_read(&st, q)
}

/// SPL's [`php_vm::ext::QuickMethodResolverFn`]: the
/// [`php_spl::QuickRead`] methods, read from the object's state as
/// [`quick_read`] does in the handler.
pub(crate) fn quick_method(class: &[u8], method: &[u8]) -> Option<php_vm::ext::QuickMethodFn> {
    let q = php_spl::quick_reader(
        std::str::from_utf8(class).ok()?,
        std::str::from_utf8(method).ok()?,
    )?;
    macro_rules! readers {
        ($($v:ident),* $(,)?) => {
            match q {
                $(php_spl::QuickRead::$v => {
                    fn read(o: &php_runtime::Obj) -> Option<Value> {
                        php_vm::object::internal::<Rc<php_spl::SplObject>, _>(o, |st| {
                            php_spl::quick_read(st, php_spl::QuickRead::$v)
                        })
                        .flatten()
                    }
                    read
                })*
            }
        };
    }
    Some(readers!(
        ListTop,
        ListBottom,
        ListCount,
        FixedSize,
        StorageCount,
        ArrayCount,
        ArrayCurrent,
        ArrayKey,
        ArrayValid,
        DualCurrent,
        DualKey,
        DualValid,
        DualInner,
        DirHasChildren,
        FilePathname,
    ))
}

fn method_handler(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let Some(key) = a.func.as_ref().map(|f| Rc::as_ptr(f) as usize) else {
        return Err(vm.throw("Error", "SPL method called without a function"));
    };
    check_stack(vm)?;
    // The method called last (a loop calls one method again and again),
    // then the table; both keyed by the builtin's address, which stays
    // the method's for the process.
    let last = LAST_METHOD.with(Cell::get);
    let found = if last.0 == key && key != 0 {
        last.1
    } else {
        let t = METHODS.with(|m| m.borrow().get(&key).copied());
        if t.is_some() {
            LAST_METHOD.with(|c| c.set((key, t)));
        }
        t
    };
    let Some(t) = found.or_else(|| {
        let f = a.func.clone()?;
        let t = resolve_target(vm, a, &f)?;
        // A per-process cache (C resolves the handler when the class is
        // registered): not the request's memory.
        php_memlimit::persistent(|| {
            METHODS.with(|m| {
                m.borrow_mut().insert(key, t);
            });
        });
        Some(t)
    }) else {
        return Err(vm.throw(
            "Error",
            &format!(
                "Unknown SPL method {}()",
                a.func
                    .as_ref()
                    .map(|f| f.name.to_string_lossy())
                    .unwrap_or_default()
            ),
        ));
    };
    if t.deprecated {
        if let Some(msg) = php_spl::classes::deprecation_message(t.class, t.def.name) {
            vm.raise(8192, &msg)?;
        }
    }
    // `top()`, `count()` & co.: straight from the object's state (the
    // general path below matches the class and method by name and sets
    // up a host); anything else it answers (an empty list's exception)
    // is left to it.
    if let Some(v) = quick_read(t, a) {
        return Ok(v);
    }
    if let Some(e) = disabled_sort(vm, t) {
        return Err(e);
    }
    if t.class == "SplFixedArray"
        && t.def.name == "offsetGet"
        && a.at(0).is_null()
        && !vm.zend_is_direct_call()
    {
        // `$b = &$fa[]` / `f($fa[])`: the VM calls the `read_dimension`
        // hook only for intermediate appends and falls back to
        // `offsetGet(null)` for a final one.
        return Err(vm.throw("Error", "[] operator not supported for SplFixedArray"));
    }
    let mut args = collect_args(a, t);
    let this = a.this.clone();
    if t.class == "IteratorIterator" && t.def.name == "__construct" {
        downcast_aggregate(vm, &mut args)?;
    }
    let callback_resolved = resolve_filter_callback(vm, t, &mut args)?;
    if t.class == "SplFixedArray" && t.def.name == "getIterator" && args.is_empty() {
        if let Some((obj, st)) = this
            .as_ref()
            .and_then(|o| Some((o.clone(), spl_state_of(o)?)))
        {
            // `zend_create_internal_iterator_zval` over the class's own
            // iterator: `php-spl` resolves it through `get_iterator`, which
            // re-enters a user `getIterator()` override (infinite recursion).
            // `spl_fixedarray_get_iterator` takes its own object handle
            // (`zend_iterator_init`) before the `InternalIterator` object.
            let it = php_spl::iter::with_handle(
                Box::new(php_spl::fixedarray::FixedArrayIter::new(obj, st)),
                Box::new(php_vm::object::HandleGuard::reserve()),
            );
            return crate::iter::new_internal_iterator(vm, it);
        }
    }
    // The "object not initialized" checks of `$obj->m()` run in the
    // `get_method` hook (see `hooks::get_method`).
    let _entry = crate::files::enter();
    let state = this.as_ref().and_then(spl_state_of);
    let file_obj = state
        .as_ref()
        .is_some_and(|st| crate::files::is_file_state(st));
    // An iterator around another one may hold a directory or file iterator
    // over a user stream wrapper, which it steps without a method call.
    let wraps_files = !file_obj
        && !callback_resolved
        && php_streams::wrapper::has_volatile()
        && state
            .as_ref()
            .is_some_and(|st| crate::files::is_wrapping_state(st));
    if file_obj || wraps_files {
        // Streams of SplFileObject & co. may be user wrappers: run with
        // the VM lent to the stream layer.
        return crate::files::run_bridged(vm, |host| {
            php_spl::call_method_canonical(host, t.class, t.def.name, this.as_ref(), &args)
        });
    }
    if t.def.name == "unserialize" {
        // `Serializable::unserialize()`: all parts of the payload share one
        // var_hash (`PHP_VAR_UNSERIALIZE_INIT`), joined with the active
        // `unserialize()` call's when there is one.
        return vm.with_unserialize_context(|vm| {
            let r = {
                let mut host = VmHost::new(vm);
                php_spl::call_method_canonical(&mut host, t.class, t.def.name, this.as_ref(), &args)
            };
            crate::iter::finish(vm, r)
        });
    }
    let r = {
        let mut host = if callback_resolved {
            VmHost::callable_checked(vm)
        } else {
            VmHost::new(vm)
        };
        php_spl::call_method_canonical(&mut host, t.class, t.def.name, this.as_ref(), &args)
    };
    crate::iter::finish(vm, r)
}

/// `spl_dual_it_construct()` for `CallbackFilterIterator` and
/// `RecursiveCallbackFilterIterator` (`"OF"`): once the inner iterator is
/// accepted, `zend_fcall_info_init()` resolves the callback in the
/// constructing scope, raising its deprecations, and `accept()` calls that
/// resolution (`zend_call_known_fcc`) wherever the iteration runs, as do
/// the children `getChildren()` constructs with it. A callback whose
/// resolution depends on the constructing scope (`'parent::m'`, a private
/// method) reaches `php-spl` as the fake closure
/// [`Vm::resolve_kept_callable`] makes of it. Returns whether the callback
/// was resolved here, so that `php-spl`'s own check only validates.
fn resolve_filter_callback(vm: &mut Vm, t: Target, args: &mut [Value]) -> VmResult<bool> {
    let inner: &[u8] = match (t.class, t.def.name) {
        ("CallbackFilterIterator", "__construct") => b"iterator",
        ("RecursiveCallbackFilterIterator", "__construct") => b"recursiveiterator",
        _ => return Ok(false),
    };
    let inner_ok = matches!(
        args.first().map(Value::deref).map(Value::into_owned),
        Some(Owned::Object(o)) if php_vm::object::class_of(&o).instance_of_name(inner)
    );
    if !inner_ok || args.len() != 2 {
        // `php-spl` reports the argument error first.
        return Ok(false);
    }
    if let Ok(kept) = vm.resolve_kept_callable(&args[1])? {
        args[1] = kept;
    }
    Ok(true)
}

/// The VM stub signature of an SPL function.
#[must_use]
pub fn function_signature(d: &MethodDef) -> String {
    signature(d)
}

/// Forwards an unknown method call to the inner (current sub-) iterator.
/// A native `__call` receives the call's own arguments (unpacked); the
/// method name comes from [`Vm::magic_call_name`].
/// `ClassHooks::forward_methods_to` of the dual and recursive iterators:
/// the iterator whose methods `spl_dual_it_get_method` /
/// `spl_recursive_it_get_method` resolve (so `method_exists()` sees them).
fn forward_methods_to(vm: &mut Vm, this: &Obj) -> VmResult<Option<Obj>> {
    let target = {
        let _entry = crate::files::enter();
        let mut host = VmHost::new(vm);
        php_spl::handlers::method_target(&mut host, this)
    };
    target.map_err(|e| rt_throw(vm, e))
}

fn forward_call(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let Some(this) = a.this.clone() else {
        return Ok(Value::Null);
    };
    let name = vm.magic_call_name();
    let call_args: Vec<Value> = a.values.iter().map(Value::deref).collect();
    let target = {
        let _entry = crate::files::enter();
        let mut host = VmHost::new(vm);
        php_spl::handlers::method_target(&mut host, &this)
    };
    let target = target.map_err(|e| rt_throw(vm, e))?;
    if let (Some(name), Some(inner)) = (&name, target) {
        let lc = name.to_ascii_lowercase();
        let icls = php_vm::object::class_of(&inner);
        if icls.find_method(lc.as_bytes()).is_some() || icls.magic.call.is_some() {
            return vm.call_method_by_name(&inner, &name.to_string_lossy(), call_args);
        }
    }
    let shown = name.map_or_else(|| "__call".to_string(), |n| n.to_string_lossy());
    let t = vm.throw(
        "Error",
        &format!(
            "Call to undefined method {}::{shown}()",
            this.class_name().to_string_lossy()
        ),
    );
    if let Throw::Exception(e) = &t {
        drop_top_trace_frame(e);
    }
    Err(t)
}

/// Removes the innermost frame (our `__call`) from an exception's trace:
/// PHP raises "Call to undefined method" while resolving the call, before
/// any frame is pushed.
fn drop_top_trace_frame(e: &Obj) {
    let cls = php_vm::object::class_of(e).clone();
    let Some(pi) = cls.props.iter().find(|p| p.name.as_bytes() == b"trace") else {
        return;
    };
    let d = php_vm::object::data(e);
    let mut slots = d.slots.borrow_mut();
    if let Some(Kind::Array(frames)) = slots
        .get(pi.slot as usize)
        .and_then(Value::as_opt)
        .map(|v| v.kind())
    {
        let rest: Vec<Value> = frames.values().skip(1).cloned().collect();
        slots[pi.slot as usize] = Value::Array(php_runtime::ZArray::from_values(rest));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lit(src: &str, class: &str) -> Option<String> {
        eval_default(src, class).as_ref().and_then(literal)
    }

    #[test]
    fn defaults_evaluate() {
        assert_eq!(lit("null", "").as_deref(), Some("null"));
        assert_eq!(lit("2 * 1024 * 1024", "").as_deref(), Some("2097152"));
        assert_eq!(
            lit("self::LEAVES_ONLY", "RecursiveIteratorIterator").as_deref(),
            Some("0")
        );
        assert_eq!(lit("\"\\\"\"", "").as_deref(), Some("'\"'"));
        assert_eq!(lit("\"\\\\\"", "").as_deref(), Some("'\\\\'"));
        assert_eq!(
            lit("PHP_INT_MAX", "").as_deref(),
            Some("9223372036854775807")
        );
    }

    #[test]
    fn spl_ancestry_matches_the_class_table() {
        for c in php_spl::classes::class_table() {
            for a in [
                "IteratorIterator",
                "RecursiveIteratorIterator",
                "DirectoryIterator",
                "SplFileObject",
            ] {
                assert_eq!(
                    extends_spl(c, a),
                    php_spl::classes::is_subclass_of(c.name, a),
                    "{} / {a}",
                    c.name
                );
            }
        }
        let glob = spl_class("GlobIterator").expect("GlobIterator");
        assert!(uncloneable(glob) && owns_stream(glob));
        let temp = spl_class("splTEMPfileobject").expect("any case");
        assert!(uncloneable(temp) && owns_stream(temp));
        assert!(!uncloneable(
            spl_class("ArrayIterator").expect("ArrayIterator")
        ));
    }

    #[test]
    fn signature_table_follows_the_class_table() {
        let t = tables();
        for (i, c) in php_spl::classes::class_table().iter().enumerate() {
            assert_eq!(t.by_name.get(c.name), Some(&i));
            assert_eq!(t.sigs[i].len(), c.methods.len());
            for (d, sig) in c.methods.iter().zip(&t.sigs[i]) {
                assert_eq!(*sig, signature(d));
            }
        }
    }

    #[test]
    fn named_defaults_ignore_case() {
        assert_eq!(lit("NULL", "").as_deref(), Some("null"));
        assert_eq!(lit("True", "").as_deref(), Some("true"));
        assert_eq!(lit("false", "").as_deref(), Some("false"));
        assert_eq!(lit("[]", "").as_deref(), Some("[]"));
        assert_eq!(lit("Sort_Regular", "").as_deref(), Some("0"));
        assert_eq!(lit("COUNT_NORMAL", "").as_deref(), Some("0"));
        assert_eq!(lit("PREG_SPLIT_NO_EMPTY", "").as_deref(), Some("1"));
    }

    #[test]
    fn signatures_render() {
        let (_, m) = php_spl::classes::find_method("SplFileObject", "fgetcsv").expect("method");
        assert_eq!(
            signature(m),
            "fgetcsv(string $separator = \",\", string $enclosure = \"\\\"\", string $escape = \"\\\\\"): array|false"
        );
        let (_, m) =
            php_spl::classes::find_method("CallbackFilterIterator", "__construct").expect("ctor");
        assert_eq!(
            signature(m),
            "__construct(@unchecked Iterator $iterator, @unchecked callable $callback)"
        );
        let (_, m) = php_spl::classes::find_method("ArrayObject", "exchangeArray").expect("method");
        assert_eq!(
            signature(m),
            "exchangeArray(@unchecked array|object $array): array"
        );
        let (_, m) = php_spl::classes::find_method("ArrayIterator", "__construct").expect("ctor");
        assert_eq!(
            signature(m),
            "__construct(@unchecked array|object $array = [], @unchecked int $flags = 0)"
        );
    }
}
