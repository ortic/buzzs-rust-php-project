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
    /// The names a call passes on ([`php_spl::call_method_named`]), from
    /// the first call that needs them ([`names_of`]).
    names: Option<&'static php_spl::MethodNames>,
    /// What the handler does for this method beyond the call ([`special`]):
    /// none of it for most, which then compare no names.
    special: u8,
}

/// [`Target::special`]: the methods [`method_handler`] treats apart, told
/// once per method where every call compared its class and name with
/// each of them.
mod special {
    /// An `ArrayObject`/`ArrayIterator` sort method (`disabled_sort`).
    pub(super) const SORT: u8 = 1;
    /// `SplFixedArray::offsetGet()`.
    pub(super) const FIXED_OFFSET_GET: u8 = 1 << 1;
    /// `SplFixedArray::getIterator()`.
    pub(super) const FIXED_GET_ITERATOR: u8 = 1 << 2;
    /// `IteratorIterator::__construct()`.
    pub(super) const ITERATOR_CONSTRUCT: u8 = 1 << 3;
    /// `CallbackFilterIterator::__construct()` and the recursive one's.
    pub(super) const FILTER_CONSTRUCT: u8 = 1 << 4;
    /// `unserialize()` of any class.
    pub(super) const UNSERIALIZE: u8 = 1 << 5;
    /// The methods whose arguments the handler rewrites before the call.
    pub(super) const REWRITES_ARGS: u8 = ITERATOR_CONSTRUCT | FILTER_CONSTRUCT;

    /// The bits of method `name` (as declared) of SPL class `class`.
    pub(super) fn of(class: &str, name: &str) -> u8 {
        let mut s = 0;
        if matches!(class, "ArrayObject" | "ArrayIterator")
            && super::SORTS.iter().any(|x| x.eq_ignore_ascii_case(name))
        {
            s |= SORT;
        }
        s |= match (class, name) {
            ("SplFixedArray", "offsetGet") => FIXED_OFFSET_GET,
            ("SplFixedArray", "getIterator") => FIXED_GET_ITERATOR,
            ("IteratorIterator", "__construct") => ITERATOR_CONSTRUCT,
            ("CallbackFilterIterator" | "RecursiveCallbackFilterIterator", "__construct") => {
                FILTER_CONSTRUCT
            }
            _ => 0,
        };
        if name == "unserialize" {
            s |= UNSERIALIZE;
        }
        s
    }
}

/// The array functions the `ArrayObject`/`ArrayIterator` methods of the
/// same name call (`spl_array_method`).
const SORTS: &[&str] = &[
    "asort",
    "ksort",
    "uasort",
    "uksort",
    "natsort",
    "natcasesort",
];

/// The [`php_spl::MethodNames`] of target `t`, the method registered under
/// `key`: made at its first call that needs them (not for every method at
/// startup) and kept with the target.
fn names_of(key: usize, t: Target) -> &'static php_spl::MethodNames {
    if let Some(n) = t.names {
        return n;
    }
    // (Per process, as the table of targets: not the request's memory.)
    let n = php_memlimit::persistent(|| php_spl::method_names(t.class, t.def.name));
    let t = Target {
        names: Some(n),
        ..t
    };
    METHODS.with(|m| {
        if let Some(e) = m.borrow_mut().get_mut(&key) {
            *e = t;
        }
    });
    note_recent(key, Some(t));
    n
}

/// A map keyed by `Builtin` addresses (no protection against chosen keys
/// is needed: the keys are the VM's own pointers).
type PtrMap<V> = HashMap<usize, V, rustc_hash::FxBuildHasher>;

thread_local! {
    /// Native method handlers, keyed by the address of their `Builtin`.
    static METHODS: RefCell<PtrMap<Target>> = RefCell::new(PtrMap::default());
    /// Entries of [`METHODS`] found before, `(key, target)`, each at the
    /// place its key gives it ([`recent_at`]): a loop calls the same few
    /// methods again and again.
    static RECENT: [Cell<(usize, Option<Target>)>; RECENTS] =
        const { [const { Cell::new((0, None)) }; RECENTS] };
}

/// The places of [`RECENT`].
const RECENTS: usize = 32;

/// The place in [`RECENT`] of a `Builtin`'s address.
fn recent_at(key: usize) -> usize {
    (key >> 4 ^ key >> 9) % RECENTS
}

fn note_recent(key: usize, t: Option<Target>) {
    RECENT.with(|r| r[recent_at(key)].set((key, t)));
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
    if php_spl::object::canonical_class(c.name).is_some() {
        // (`hooks::create` gives each instance its state.)
        b = b.flags(class_flags::NATIVE_STATE);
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
        if extends_spl(c, "ArrayObject") || extends_spl(c, "ArrayIterator") {
            crate::hooks::add_property_handlers(&mut hooks);
        }
        if extends_spl(c, "IteratorIterator") || extends_spl(c, "RecursiveIteratorIterator") {
            hooks.forward_methods_to = Some(forward_methods_to);
        }
        if ["SplFileObject", "GlobIterator", "RecursiveIteratorIterator"]
            .iter()
            .any(|base| extends_spl(c, base))
        {
            crate::hooks::add_method_check(&mut hooks);
        }
        b = b.hooks(hooks);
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
                            names: None,
                            special: special::of(c.name, d.name),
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

/// How many arguments `php-spl` gets ([`collect_args`]): up to the last
/// one passed, or all of a variadic method's.
fn arg_count(args: &Args, target: Target) -> usize {
    let variadic = target.def.params.last().is_some_and(|p| p.variadic);
    if variadic {
        args.values.len()
    } else {
        args.passed.iter().rposition(|&p| p).map_or(0, |i| i + 1)
    }
}

/// The call's own values when they are what [`collect_args`] would copy:
/// every argument up to the last one passed was passed itself (no
/// parameter skipped by a named argument needs its default). The usual
/// call, which then copies no argument and allocates no list.
fn args_as_passed(args: &Args, target: Target) -> Option<&[Value]> {
    let count = arg_count(args, target);
    let values: &[Value] = &args.values;
    if args.passed.iter().take(count).all(|&p| p) {
        values.get(..count)
    } else {
        None
    }
}

/// The arguments as `php-spl` expects them: only the passed ones, with
/// parameters skipped by named arguments filled with their defaults.
fn collect_args(args: &Args, target: Target) -> Vec<Value> {
    let count = arg_count(args, target);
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
        Value::Str(ZStr::from_message(&format!(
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
                        names: None,
                        special: special::of(c.name, d.name),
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
/// has one: no argument passed (defaults filled in are not), no user subclass
/// override of a delegated method, and the object's state answers.
fn quick_read(t: Target, a: &Args) -> Option<Value> {
    let q = t.quick?;
    if !a.values.is_empty() && (a.passed.len() != a.values.len() || a.passed.iter().any(|&p| p)) {
        return None;
    }
    let o = a.this.as_ref()?;
    if let Some(m) = q.native_method() {
        if crate::host::is_user_method(php_vm::object::class_of(o), m) {
            return None;
        }
    }
    let st = spl_state_of(o)?;
    php_spl::quick_read(&st, q)
}

/// The [`php_spl::QuickRead`] `q` on `o`: not when a user subclass declares
/// the method `q` would delegate to ([`php_spl::QuickRead::native_method`]).
#[inline]
fn quick_read_on(o: &php_runtime::Obj, q: php_spl::QuickRead) -> Option<Value> {
    if let Some(m) = q.native_method() {
        if crate::host::is_user_method(php_vm::object::class_of(o), m) {
            return None;
        }
    }
    php_vm::object::internal::<Rc<php_spl::SplObject>, _>(o, |st| php_spl::quick_read(st, q))
        .flatten()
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
                        quick_read_on(o, php_spl::QuickRead::$v)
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
        ListIsEmpty,
        ListValid,
        ListCurrent,
        ListKey,
        FixedSize,
        StorageCount,
        StorageValid,
        StorageCurrent,
        StorageKey,
        ArrayCount,
        ArrayCopy,
        ArrayCurrent,
        ArrayKey,
        ArrayValid,
        DualCurrent,
        DualKey,
        DualValid,
        DualInner,
        DualValidOwn,
        DirHasChildren,
        FileIsDir,
        FileIsFile,
        FilePathname,
        FileFilename,
        FilePath,
        FileExtension,
        DirEntryName,
        DirIsDot,
        DirIndex,
        DirValid,
        DirKey,
        DirSubPath,
    ))
}

/// SPL's [`php_vm::ext::QuickCallResolverFn`]: one native function per
/// [`php_spl::QuickCall`] method, carried out on the object's state as
/// the handler would with these arguments, or declining.
pub(crate) fn quick_call_method(class: &[u8], method: &[u8]) -> Option<php_vm::ext::QuickCallFn> {
    let q = php_spl::quick_caller(
        std::str::from_utf8(class).ok()?,
        std::str::from_utf8(method).ok()?,
    )?;
    macro_rules! callers {
        ($($v:ident),* $(,)?) => {
            match q {
                $(php_spl::QuickCall::$v => {
                    fn call(o: &php_runtime::Obj, args: &[Value]) -> Option<Value> {
                        quick_call_on(o, php_spl::QuickCall::$v, args)
                    }
                    call
                })*
            }
        };
    }
    Some(callers!(
        ArrayGet,
        ArraySet,
        ArrayExists,
        ArrayUnset,
        ArrayAppend,
        ArrayNext,
        ArrayRewind,
        ArrayConstruct,
        DualNext,
        DualRewind,
        LimitNext,
        LimitRewind,
        CachingNext,
        CachingRewind,
        InfiniteNext,
        NoRewindNext,
        AppendNext,
        DirNext,
        DirRewind,
        TreeRewind,
        DirHasChildren,
        FileConstruct,
        FixedGet,
        FixedSet,
        FixedExists,
        FixedUnset,
        ListPush,
        ListUnshift,
        ListPop,
        ListShift,
        ListRewind,
        ListNext,
        ListGet,
        ListSet,
        ListExists,
        ListUnset,
        HeapInsert,
        HeapExtract,
        QueueInsert,
        QueueExtract,
        HeapEmpty,
        HeapValid,
        HeapCount,
        HeapTop,
        StorageGet,
        StorageExists,
        StorageSet,
        StorageUnset,
        StorageRewind,
        StorageNext,
    ))
}

/// The [`php_spl::QuickCall`] `q` on `o`: not when a user class declares
/// the method `q` would hand part of its work to
/// ([`php_spl::QuickCall::native_method`]).
#[inline]
fn quick_call_on(o: &php_runtime::Obj, q: php_spl::QuickCall, args: &[Value]) -> Option<Value> {
    if let Some(m) = q.native_method() {
        if crate::host::is_user_method(php_vm::object::class_of(o), m) {
            return None;
        }
    }
    php_vm::object::internal::<Rc<php_spl::SplObject>, _>(o, |st| php_spl::quick_call(st, q, args))
        .flatten()
}

fn method_handler(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let Some(key) = a.func.as_ref().map(|f| Rc::as_ptr(f) as usize) else {
        return Err(vm.throw("Error", "SPL method called without a function"));
    };
    check_stack(vm)?;
    // The methods called before, then the table; both keyed by the
    // builtin's address, which stays the method's for the process.
    let last = RECENT.with(|r| r[recent_at(key)].get());
    let found = if last.0 == key && key != 0 {
        last.1
    } else {
        let t = METHODS.with(|m| m.borrow().get(&key).copied());
        if t.is_some() {
            note_recent(key, t);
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
    if t.special & special::SORT != 0 {
        if let Some(e) = disabled_sort(vm, t) {
            return Err(e);
        }
    }
    if t.special & special::FIXED_OFFSET_GET != 0 && a.at(0).is_null() && !vm.zend_is_direct_call()
    {
        // `$b = &$fa[]` / `f($fa[])`: the VM calls the `read_dimension`
        // hook only for intermediate appends and falls back to
        // `offsetGet(null)` for a final one.
        return Err(vm.throw("Error", "[] operator not supported for SplFixedArray"));
    }
    let this = a.this.clone();
    // The arguments: the call's own where they can be handed on as they
    // are, else collected (and rewritten, for the two constructors).
    let mut collected: Vec<Value>;
    let mut callback_resolved = false;
    let args: &[Value] = if t.special & special::REWRITES_ARGS != 0 {
        collected = collect_args(a, t);
        if t.special & special::ITERATOR_CONSTRUCT != 0 {
            downcast_aggregate(vm, &mut collected)?;
        }
        callback_resolved = resolve_filter_callback(vm, t, &mut collected)?;
        &collected
    } else if let Some(own) = args_as_passed(a, t) {
        own
    } else {
        collected = collect_args(a, t);
        &collected
    };
    if t.special & special::FIXED_GET_ITERATOR != 0 && args.is_empty() {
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
    let names = names_of(key, t);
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
            php_spl::call_method_named(host, names, this.as_ref(), args)
        });
    }
    if t.special & special::UNSERIALIZE != 0 {
        // `Serializable::unserialize()`: all parts of the payload share one
        // var_hash (`PHP_VAR_UNSERIALIZE_INIT`), joined with the active
        // `unserialize()` call's when there is one.
        return vm.with_unserialize_context(|vm| {
            let r = {
                let mut host = VmHost::new(vm);
                php_spl::call_method_named(&mut host, names, this.as_ref(), args)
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
        php_spl::call_method_named(&mut host, names, this.as_ref(), args)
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

/// `ClassHooks::forward_methods_to` of the dual and recursive iterators:
/// the iterator whose methods `spl_dual_it_get_method` /
/// `spl_recursive_it_get_method` look in for those the class lacks.
fn forward_methods_to(vm: &mut Vm, this: &Obj) -> VmResult<Option<Obj>> {
    let target = {
        let _entry = crate::files::enter();
        let mut host = VmHost::new(vm);
        php_spl::handlers::method_target(&mut host, this)
    };
    target.map_err(|e| rt_throw(vm, e))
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
