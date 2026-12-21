// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Classes: compiled declarations and linked runtime class entries.

use crate::func::{Func, Method, UserFunction};
use crate::opcode::Code;
pub use crate::resetcell::ResetCell;
use crate::types::TypeDecl;
use php_runtime::{Value, ZStr};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fmt;
use std::rc::Rc;

/// A member table of a class keyed by name: php-src's `zend_hash` of
/// `function_table`, `properties_info` and `constants_table`, which hashes
/// with the cheap `zend_inline_hash_func` (cached in the `zend_string`).
/// The keys are declared names, not request data, so the unseeded
/// [`rustc_hash::FxHasher`] needs no protection against chosen-key collisions; the
/// standard `SipHash` cost about 280 instructions per lookup of a short
/// name. Iteration order is fixed per build and, as with any hash map,
/// means nothing: declaration order lives in [`Class::consts`],
/// [`Class::props`], [`Class::static_props`] and [`Class::method_order`].
pub type NameMap<V> = HashMap<ZStr, V, rustc_hash::FxBuildHasher>;

/// A set of names hashed as [`NameMap`] hashes them.
pub type NameSet = std::collections::HashSet<ZStr, rustc_hash::FxBuildHasher>;

/// An empty [`NameMap`] that holds `capacity` entries without regrowing.
#[must_use]
pub fn name_map_with_capacity<V>(capacity: usize) -> NameMap<V> {
    HashMap::with_capacity_and_hasher(capacity, rustc_hash::FxBuildHasher)
}

/// Class flags (`ZEND_ACC_*` subset) stored in [`Class::flags`].
pub mod cflags {
    /// `abstract class` (explicit) or class with abstract methods.
    pub const ABSTRACT: u32 = 1 << 0;
    /// `final class`
    pub const FINAL: u32 = 1 << 1;
    /// `interface`
    pub const INTERFACE: u32 = 1 << 2;
    /// `trait`
    pub const TRAIT: u32 = 1 << 3;
    /// `enum`
    pub const ENUM: u32 = 1 << 4;
    /// `readonly class`
    pub const READONLY: u32 = 1 << 5;
    /// Anonymous class.
    pub const ANON: u32 = 1 << 6;
    /// `#[AllowDynamicProperties]` (or inherited / stdClass).
    pub const ALLOW_DYNAMIC: u32 = 1 << 7;
    /// Internal (builtin) class.
    pub const INTERNAL: u32 = 1 << 8;
    /// Instances cannot be created with `new` (Closure, Generator...).
    pub const NO_NEW: u32 = 1 << 9;
    /// Cannot be serialized.
    pub const NOT_SERIALIZABLE: u32 = 1 << 10;
    /// Explicitly declared `abstract`.
    pub const EXPLICIT_ABSTRACT: u32 = 1 << 11;
    /// Has `#[\Deprecated]`.
    pub const DEPRECATED: u32 = 1 << 12;
    /// Cannot be cloned.
    pub const NO_CLONE: u32 = 1 << 13;
    /// `@strict-properties` internal class: creating a dynamic property is
    /// an `Error` (`ZEND_ACC_NO_DYNAMIC_PROPERTIES`).
    pub const NO_DYNAMIC_PROPERTIES: u32 = 1 << 14;
    /// Declared in its file's top-level statement list
    /// (`ZEND_ACC_TOP_LEVEL`): not inside an `if`, a loop, a function or
    /// another block. Preloading links only these (and anonymous classes)
    /// when the preload script has run.
    pub const TOP_LEVEL: u32 = 1 << 15;
    /// At least one strict ancestor class declares a `private` instance or
    /// static property. When clear, a property lookup on this class never
    /// needs to probe an ancestor scope's map for hidden parent-private
    /// properties.
    pub const HAS_ANCESTOR_PRIVATE: u32 = 1 << 16;
}

/// An attribute applied to a declaration (for Reflection).
#[derive(Clone, Debug)]
pub struct AttributeInfo {
    /// Resolved attribute class name.
    pub name: ZStr,
    /// Arguments: (name for named args, value expression).
    pub args: Vec<(Option<ZStr>, ConstExpr)>,
    /// Source line.
    pub line: u32,
    /// `ZEND_ATTRIBUTE_STRICT_TYPES`: whether the declaring file used
    /// `strict_types=1` (applied when instantiating the attribute).
    pub strict: bool,
    /// The arguments as they are written, when the attribute was compiled
    /// from source in this process ([`AttributeSource`]).
    pub source: Option<Rc<AttributeSource>>,
    /// The class `name` was found to be in this request
    /// ([`AttrClassCache`]).
    pub class_cache: AttrClassCache,
}

/// The class an attribute's name was last found to name, and the request
/// it was found in (`classlink::request_epoch`): within one request a
/// name that names a class names it for good (no class leaves the class
/// table, an alias takes no taken name), so `getAttributes($class,
/// IS_INSTANCEOF)` looks each attribute's class up once a request, where a
/// lookup by name of each, on every call, was 2.2 million class lookups
/// in a framework application's unit tests. Held weakly; a miss is not
/// kept (autoloading may declare the class later). Cloned along.
#[derive(Clone, Debug, Default)]
pub struct AttrClassCache(std::cell::RefCell<Option<(u64, std::rc::Weak<Class>)>>);

impl AttrClassCache {
    /// The class found in request `epoch`, if it still is.
    pub(crate) fn get(&self, epoch: u64) -> Option<Rc<Class>> {
        let slot = self.0.try_borrow().ok()?;
        match slot.as_ref() {
            Some((e, w)) if *e == epoch => w.upgrade(),
            _ => None,
        }
    }

    /// Records `c` as found in request `epoch`.
    pub(crate) fn set(&self, epoch: u64, c: &Rc<Class>) {
        if let Ok(mut slot) = self.0.try_borrow_mut() {
            *slot = Some((epoch, Rc::downgrade(c)));
        }
    }
}

/// The arguments of an attribute as they are written, kept from compilation
/// for `ReflectionAttribute::__toString()`: php-src prints the constant
/// expression it compiled (`zend_ast_export`), for which it needs neither
/// the source file (code from `eval()` has none) nor the argument's value
/// (`new MissingClass` has none).
#[derive(Clone, Debug)]
pub struct AttributeSource {
    /// The namespace the attribute is used in: the names in the texts that
    /// are not fully qualified resolve against it.
    pub namespace: ZStr,
    /// One text per argument, in order: its source, with the names that
    /// `use` imports resolve spliced in fully qualified (as a parameter's
    /// `default_text`).
    pub args: Vec<String>,
}

/// A constant expression: a literal value or code that computes it (run in
/// the scope of the declaring class).
#[derive(Clone)]
pub enum ConstExpr {
    /// Already a value.
    Value(Value),
    /// Code computing the value (ends with `Return`).
    Code(Rc<Code>),
}

impl fmt::Debug for ConstExpr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConstExpr::Value(v) => write!(f, "Value({v:?})"),
            ConstExpr::Code(_) => f.write_str("Code"),
        }
    }
}

/// A compiled class constant declaration.
#[derive(Clone, Debug)]
pub struct ConstDecl {
    /// Name.
    pub name: ZStr,
    /// Value.
    pub value: ConstExpr,
    /// Visibility and `final` flags.
    pub flags: u32,
    /// Declared type.
    pub ty: Option<TypeDecl>,
    /// Doc comment.
    pub doc_comment: Option<ZStr>,
    /// Attributes.
    pub attributes: Vec<AttributeInfo>,
    /// Line.
    pub line: u32,
    /// How many of the enum's cases are declared before this constant: its
    /// place among the cases in declaration order
    /// ([`ClassDecl::own_constants`]).
    pub cases_before: u32,
}

/// One of a class declaration's own constants or enum cases, in
/// [`ClassDecl::own_constants`] order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OwnConstant {
    /// `consts[i]`.
    Const(usize),
    /// `cases[i]`.
    Case(usize),
}

/// Property hooks (`get`/`set`).
#[derive(Clone, Debug, Default)]
pub struct PropHooks {
    /// The `get` hook.
    pub get: Option<Rc<UserFunction>>,
    /// The `set` hook.
    pub set: Option<Rc<UserFunction>>,
    /// `final` flags of the hooks (get, set).
    pub final_get: bool,
    /// `final` on the set hook.
    pub final_set: bool,
    /// Whether the hooks are abstract (interface/abstract property).
    pub abstract_get: bool,
    /// Abstract set hook.
    pub abstract_set: bool,
    /// Class that declares the hooks.
    pub class: ZStr,
}

/// A compiled property declaration.
#[derive(Clone, Debug)]
pub struct PropDecl {
    /// Name.
    pub name: ZStr,
    /// Default value (`None`: no default — uninitialized when typed, `null`
    /// otherwise).
    pub default: Option<ConstExpr>,
    /// Flags (visibility, static, readonly).
    pub flags: u32,
    /// Declared type.
    pub ty: Option<TypeDecl>,
    /// Doc comment.
    pub doc_comment: Option<ZStr>,
    /// Attributes.
    pub attributes: Vec<AttributeInfo>,
    /// Line.
    pub line: u32,
    /// Property hooks.
    pub hooks: Option<Rc<PropHooks>>,
}

/// A compiled method declaration.
#[derive(Clone, Debug)]
pub struct MethodDecl {
    /// Name as written.
    pub name: ZStr,
    /// `name` in lower case, the method table's key: made once when the
    /// method is compiled rather than each time its class is linked (a
    /// fresh lower-case copy per method and request, hashed again).
    pub lc_name: ZStr,
    /// The compiled function.
    pub func: Rc<UserFunction>,
    /// Flags.
    pub flags: u32,
}

/// A trait adaptation rule.
#[derive(Clone, Debug)]
pub enum TraitRule {
    /// `T::m insteadof A, B`
    Precedence {
        /// Trait name.
        trait_name: ZStr,
        /// Method.
        method: ZStr,
        /// Excluded traits.
        insteadof: Vec<ZStr>,
    },
    /// `[T::]m as [visibility] [alias]`
    Alias {
        /// Trait name, if given.
        trait_name: Option<ZStr>,
        /// Method.
        method: ZStr,
        /// New flags (visibility/final), 0 for none.
        flags: u32,
        /// New name.
        alias: Option<ZStr>,
    },
}

/// The kind of class-like.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClassKind {
    /// `class`
    Class,
    /// `interface`
    Interface,
    /// `trait`
    Trait,
    /// `enum`
    Enum,
}

/// A compiled (unlinked) class declaration.
#[derive(Clone, Debug)]
pub struct ClassDecl {
    /// Fully qualified name (generated for anonymous classes).
    pub name: ZStr,
    /// Kind.
    pub kind: ClassKind,
    /// Class flags.
    pub flags: u32,
    /// Parent class name.
    pub parent: Option<ZStr>,
    /// Implemented (or, for interfaces, extended) interfaces.
    pub interfaces: Vec<ZStr>,
    /// Used traits.
    pub traits: Vec<ZStr>,
    /// Trait rules.
    pub trait_rules: Vec<TraitRule>,
    /// Constants.
    pub consts: Vec<ConstDecl>,
    /// Properties.
    pub props: Vec<PropDecl>,
    /// Methods.
    pub methods: Vec<MethodDecl>,
    /// Enum cases (name, value expression), in order.
    pub cases: Vec<(ZStr, Option<ConstExpr>, u32)>,
    /// Attributes of each enum case (parallel to `cases`).
    pub case_attributes: Vec<Vec<AttributeInfo>>,
    /// Doc comment of each enum case (parallel to `cases`).
    pub case_doc_comments: Vec<Option<ZStr>>,
    /// Enum backing type (`mask::LONG` or `mask::STRING`).
    pub backing: Option<u32>,
    /// Attributes.
    pub attributes: Vec<AttributeInfo>,
    /// Doc comment.
    pub doc_comment: Option<ZStr>,
    /// File.
    pub filename: ZStr,
    /// First line.
    pub line_start: u32,
    /// Last line.
    pub line_end: u32,
}

impl ClassDecl {
    /// The class's own constants and enum cases in declaration order: the
    /// order `zend_compile_class_decl` adds them to `constants_table`
    /// (`zend_compile_class_const_decl`, `zend_compile_enum_case`), which
    /// `ReflectionClass::getConstants()` shows.
    pub fn own_constants(&self) -> Vec<OwnConstant> {
        let mut order = Vec::with_capacity(self.consts.len() + self.cases.len());
        let mut next_case = 0;
        for (i, c) in self.consts.iter().enumerate() {
            let before = usize::try_from(c.cases_before)
                .unwrap_or(usize::MAX)
                .min(self.cases.len());
            order.extend((next_case..before).map(OwnConstant::Case));
            next_case = next_case.max(before);
            order.push(OwnConstant::Const(i));
        }
        order.extend((next_case..self.cases.len()).map(OwnConstant::Case));
        order
    }
}

/// A declared instance property.
#[derive(Clone, Debug)]
pub struct PropInfo {
    /// Name.
    pub name: ZStr,
    /// Slot index in objects.
    pub slot: u32,
    /// Flags (visibility, readonly, static).
    pub flags: u32,
    /// Declared type.
    pub ty: Option<TypeDecl>,
    /// Declaring class name (case preserved).
    pub class: ZStr,
    /// Default value expression.
    pub default: Option<ConstExpr>,
    /// Doc comment.
    pub doc_comment: Option<ZStr>,
    /// Attributes.
    pub attributes: Vec<AttributeInfo>,
    /// Property hooks.
    pub hooks: Option<Rc<PropHooks>>,
}

impl PropInfo {
    /// Whether the property is virtual (hooked, no backing store).
    pub fn is_virtual(&self) -> bool {
        self.flags & crate::func::flags::VIRTUAL != 0
    }
    /// Visibility bits.
    pub fn visibility(&self) -> u32 {
        self.flags & crate::func::flags::VISIBILITY
    }
    /// Whether the property is readonly.
    pub fn is_readonly(&self) -> bool {
        self.flags & crate::func::flags::READONLY != 0
    }
}

/// A static property (storage shared with the parent unless redeclared).
#[derive(Clone, Debug)]
pub struct StaticProp {
    /// Name.
    pub name: ZStr,
    /// Flags.
    pub flags: u32,
    /// Type.
    pub ty: Option<TypeDecl>,
    /// Declaring class name.
    pub class: ZStr,
    /// The storage slot (shared with subclasses that do not redeclare
    /// the property); may hold a `Value::Reference`.
    pub cell: Rc<RefCell<Value>>,
    /// Default expression (evaluated on first use).
    pub default: Option<ConstExpr>,
    /// Whether the default has been evaluated.
    pub initialized: Rc<Cell<bool>>,
    /// Doc comment.
    pub doc_comment: Option<ZStr>,
}

/// A class constant (lazily evaluated).
#[derive(Clone, Debug)]
pub struct ClassConst {
    /// Name.
    pub name: ZStr,
    /// The value once evaluated.
    pub value: ResetCell<Option<Value>>,
    /// The expression.
    pub expr: ConstExpr,
    /// Flags (visibility, final).
    pub flags: u32,
    /// Declaring class name.
    pub class: ZStr,
    /// Type.
    pub ty: Option<TypeDecl>,
    /// Whether this is an enum case.
    pub is_case: bool,
    /// Whether evaluation is in progress (recursion detection).
    pub evaluating: Cell<bool>,
    /// Doc comment.
    pub doc_comment: Option<ZStr>,
    /// Attributes.
    pub attributes: Vec<AttributeInfo>,
}

impl ClassConst {
    /// `ZEND_ACC_DEPRECATED` (`#[\Deprecated]`, which sets it): each fetch
    /// reports it, so no fetch is cached.
    #[must_use]
    pub fn is_deprecated(&self) -> bool {
        self.flags & crate::func::flags::DEPRECATED != 0
            || self
                .attributes
                .iter()
                .any(|a| a.name.eq_ignore_ascii_case(b"Deprecated"))
    }
}

/// Cached magic methods.
#[derive(Clone, Debug, Default)]
pub struct Magic {
    /// `__construct`
    pub construct: Option<Rc<Method>>,
    /// `__destruct`
    pub destruct: Option<Rc<Method>>,
    /// `__get`
    pub get: Option<Rc<Method>>,
    /// `__set`
    pub set: Option<Rc<Method>>,
    /// `__isset`
    pub isset: Option<Rc<Method>>,
    /// `__unset`
    pub unset: Option<Rc<Method>>,
    /// `__call`
    pub call: Option<Rc<Method>>,
    /// `__callStatic`
    pub call_static: Option<Rc<Method>>,
    /// `__toString`
    pub to_string: Option<Rc<Method>>,
    /// `__invoke`
    pub invoke: Option<Rc<Method>>,
    /// `__clone`
    pub clone: Option<Rc<Method>>,
    /// `__debugInfo`
    pub debug_info: Option<Rc<Method>>,
    /// `__serialize`
    pub serialize: Option<Rc<Method>>,
    /// `__unserialize`
    pub unserialize: Option<Rc<Method>>,
    /// `__sleep`
    pub sleep: Option<Rc<Method>>,
    /// `__wakeup`
    pub wakeup: Option<Rc<Method>>,
    /// The class's user `ArrayAccess` methods, worked out on first use
    /// ([`Class::user_array_access`]).
    pub array_access: ArrayAccessCache,
    /// The methods extensions call by name over and over (SPL's
    /// iterators), worked out on first use ([`Class::named_method`]).
    pub named: NamedMethodCache,
}

/// [`Magic::array_access`]: filled on first use. A copy starts empty (a
/// `Magic` copied for another class must not carry this one's methods).
#[derive(Debug, Default)]
pub struct ArrayAccessCache(std::cell::OnceCell<Option<Rc<ArrayAccessFns>>>);

impl Clone for ArrayAccessCache {
    fn clone(&self) -> Self {
        Self::default()
    }
}

/// The names [`Class::named_method`] remembers a method for: what SPL's
/// iterators call on the iterators they wrap, for every element
/// (`zend_class_iterator_funcs` keeps these per class in C).
const NAMED_METHODS: [&str; 8] = [
    "valid",
    "current",
    "key",
    "next",
    "rewind",
    "accept",
    "hasChildren",
    "getChildren",
];

/// [`Magic::named`]: one entry per name of [`NAMED_METHODS`], filled on
/// first use (the entries themselves made on the first, so a class no
/// extension calls by name carries one word). A copy starts empty, like
/// [`ArrayAccessCache`].
#[derive(Debug, Default)]
pub struct NamedMethodCache(std::cell::OnceCell<Box<NamedMethods>>);

/// The entries of a [`NamedMethodCache`], one per name of
/// [`NAMED_METHODS`].
type NamedMethods = [std::cell::OnceCell<Option<Rc<Method>>>; NAMED_METHODS.len()];

impl Clone for NamedMethodCache {
    fn clone(&self) -> Self {
        Self::default()
    }
}

/// The entry of [`NamedMethodCache`] for `name` as an extension spells it.
#[inline]
fn named_slot(name: &str) -> Option<usize> {
    // (A match: the names told apart by length first, then compared.)
    Some(match name {
        "valid" => 0,
        "current" => 1,
        "key" => 2,
        "next" => 3,
        "rewind" => 4,
        "accept" => 5,
        "hasChildren" => 6,
        "getChildren" => 7,
        _ => return None,
    })
}

/// The `ArrayAccess` methods of a class whose ancestors are all user
/// classes, each one a user function (else `None`): what a dimension of an
/// object of the class calls directly (`zend_std_read_dimension`,
/// `zend_std_write_dimension`).
#[derive(Debug, Default)]
pub struct ArrayAccessFns {
    /// `offsetGet`
    pub get: Option<Rc<Method>>,
    /// `offsetSet`
    pub set: Option<Rc<Method>>,
    /// `offsetExists`
    pub exists: Option<Rc<Method>>,
}

/// Hooks of internal classes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InternalKind {
    /// Plain class.
    None,
    /// `Throwable` implementations (set file/line/trace on creation).
    Throwable,
    /// `Closure`.
    Closure,
    /// `Generator`.
    Generator,
}

/// A linked class.
pub struct Class {
    /// Name (case preserved).
    pub name: ZStr,
    /// Lower-case name.
    pub lc_name: ZStr,
    /// Flags (`cflags`).
    pub flags: u32,
    /// Parent class.
    pub parent: Option<Rc<Class>>,
    /// All interfaces implemented (direct and inherited), each once.
    pub interfaces: Vec<Rc<Class>>,
    /// Names of directly used traits.
    pub traits: Vec<Rc<Class>>,
    /// Constants in declaration order (inherited ones included).
    pub consts: Vec<Rc<ClassConst>>,
    /// Constant lookup: index into `consts`.
    pub const_map: NameMap<usize>,
    /// Instance property infos in slot order (inherited private ones
    /// included).
    pub props: Vec<Rc<PropInfo>>,
    /// Properties accessible by name from this class's scope.
    pub prop_map: NameMap<Rc<PropInfo>>,
    /// Static properties.
    pub static_props: Vec<StaticProp>,
    /// Static property lookup: index into `static_props`.
    pub static_map: NameMap<usize>,
    /// Methods by lower-case name.
    pub methods: NameMap<Rc<Method>>,
    /// Method order (lower-case names) for `get_class_methods`.
    pub method_order: Vec<ZStr>,
    /// The methods in php-src's `function_table` order, for reflection
    /// (`reflection::order::methods`), worked out on first use: the
    /// methods of a class never change once it is linked, and the order
    /// was otherwise worked out again, the parents' included, for each
    /// `ReflectionClass::getMethods()`.
    pub reflection_methods: std::cell::OnceCell<Rc<[Rc<Method>]>>,
    /// Whether an abstract method or abstract property hook makes the
    /// class abstract (`ZEND_ACC_IMPLICIT_ABSTRACT_CLASS`), worked out on
    /// first use: php-src keeps it as a flag set while linking, and
    /// `ReflectionClass::isAbstract()` scanned every method of the class
    /// (its parents' included) on each call.
    pub implicit_abstract: std::cell::OnceCell<bool>,
    /// Magic methods.
    pub magic: Magic,
    /// Default slot values, resolved on first instantiation.
    pub defaults: ResetCell<Option<Vec<Value>>>,
    /// Borrow-free snapshot of `defaults` (`(ptr, len, all_plain)`): `ptr` is
    /// null until `defaults` is populated (non-null dangling for 0 properties),
    /// and `all_plain` is true when every default is non-refcounted so
    /// `new_defaults_plain` can copy slots with a single `memcpy`.
    pub defaults_raw: Cell<(*const Value, usize, bool)>,
    /// Enum backing type mask.
    pub backing: Option<u32>,
    /// Enum case objects by name.
    pub enum_cases: ResetCell<NameMap<Value>>,
    /// The compiled declaration (user classes).
    pub decl: Option<Rc<ClassDecl>>,
    /// Internal class kind.
    pub internal: InternalKind,
    /// Attributes.
    pub attributes: Vec<AttributeInfo>,
    /// File (user classes).
    pub filename: Option<ZStr>,
    /// Lines.
    pub line_start: u32,
    /// Last line.
    pub line_end: u32,
    /// Doc comment.
    pub doc_comment: Option<ZStr>,
    /// Whether the class has been fully linked (constants checked).
    pub linked: Cell<bool>,
    /// Native object handlers (inherited).
    pub hooks: Option<Rc<crate::ext::ClassHooks>>,
}

impl fmt::Debug for Class {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Class({})", self.name)
    }
}

impl Class {
    /// Refreshes [`Self::defaults_raw`] from [`Self::defaults`].
    #[inline]
    pub(crate) fn sync_defaults_raw(&self) {
        let d = self.defaults.borrow();
        if let Some(v) = d.as_deref() {
            let ptr = if v.is_empty() {
                std::ptr::NonNull::<Value>::dangling().as_ptr()
            } else {
                v.as_ptr()
            };
            let all_plain = v.iter().all(|x| !x.is_refcounted());
            self.defaults_raw.set((ptr, v.len(), all_plain));
        } else {
            self.defaults_raw.set((std::ptr::null(), 0, false));
        }
    }

    /// Clears [`Self::defaults_raw`] when [`Self::defaults`] is cleared.
    #[inline]
    pub(crate) fn clear_defaults_raw(&self) {
        if !self.defaults_raw.get().0.is_null() {
            self.defaults_raw.set((std::ptr::null(), 0, false));
        }
    }

    /// Whether this is an interface.
    pub fn is_interface(&self) -> bool {
        self.flags & cflags::INTERFACE != 0
    }
    /// Whether this is a trait.
    pub fn is_trait(&self) -> bool {
        self.flags & cflags::TRAIT != 0
    }
    /// Whether this is an enum.
    pub fn is_enum(&self) -> bool {
        self.flags & cflags::ENUM != 0
    }
    /// Whether the class is abstract.
    pub fn is_abstract(&self) -> bool {
        self.flags & cflags::ABSTRACT != 0
    }

    /// `instanceof_function`: whether `self` is `other` or a subclass /
    /// implementation of it.
    pub fn is_subclass_of(&self, other: &Class) -> bool {
        if std::ptr::eq(self, other) {
            return true;
        }
        if other.is_interface() {
            return self
                .interfaces
                .iter()
                .any(|i| std::ptr::eq(Rc::as_ptr(i), other));
        }
        let mut c = self.parent.as_deref();
        while let Some(p) = c {
            if std::ptr::eq(p, other) {
                return true;
            }
            c = p.parent.as_deref();
        }
        false
    }

    /// Whether `self` is `other` or derives from / implements it (by name).
    /// The user `ArrayAccess` methods of this class
    /// ([`Magic::array_access`]): `None` when it does not implement
    /// `ArrayAccess` or has an internal ancestor (whose dimension handlers
    /// are its own). A class's methods and ancestors are fixed once it is
    /// linked, so the answer is worked out once, where every dimension of
    /// its objects tested the interface by name and walked its parents.
    #[inline]
    pub fn user_array_access(self: &Rc<Class>) -> Option<&ArrayAccessFns> {
        self.magic
            .array_access
            .0
            .get_or_init(|| {
                let mut c = Some(self);
                while let Some(k) = c {
                    if k.flags & cflags::INTERNAL != 0 {
                        return None;
                    }
                    c = k.parent.as_ref();
                }
                if !self.instance_of_name(b"arrayaccess") {
                    return None;
                }
                let user = |lc: &str| {
                    self.methods
                        .get(lc.as_bytes())
                        .filter(|m| matches!(m.func, crate::func::Func::User(_)))
                        .cloned()
                };
                Some(Rc::new(ArrayAccessFns {
                    get: user("offsetget"),
                    set: user("offsetset"),
                    exists: user("offsetexists"),
                }))
            })
            .as_deref()
    }

    /// The method `name` of the class, for one of the names extensions
    /// call by name on every element ([`NAMED_METHODS`]): looked up once
    /// per class (the table does not change once the class is linked).
    /// `None` for any other name, and for a name the class has no method
    /// for: the caller looks it up as before (`__call` and its errors).
    #[inline]
    pub fn named_method(&self, name: &str) -> Option<&Rc<Method>> {
        let slot = named_slot(name)?;
        let cell = self.magic.named.0.get_or_init(Box::default).get(slot)?;
        debug_assert_eq!(NAMED_METHODS.get(slot), Some(&name));
        cell.get_or_init(|| crate::call::class_method_lc(self, name))
            .as_ref()
    }

    pub fn instance_of_name(self: &Rc<Class>, lc: &[u8]) -> bool {
        if self.lc_name.as_bytes() == lc {
            return true;
        }
        if self.interfaces.iter().any(|i| i.lc_name.as_bytes() == lc) {
            return true;
        }
        // (By reference: a clone of each parent's handle cost an increment
        // and a decrement per step, on every `ArrayAccess` dimension.)
        let mut c = self.parent.as_ref();
        while let Some(p) = c {
            if p.lc_name.as_bytes() == lc {
                return true;
            }
            c = p.parent.as_ref();
        }
        false
    }

    /// [`Class::instance_of_name`] of a class name as a script wrote it
    /// (any case, an optional leading `\`): whether `self` is that class
    /// or derives from or implements it. A name that is only an alias
    /// (`class_alias`) does not match: the caller looks it up.
    pub fn instance_of_name_ci(&self, name: &[u8]) -> bool {
        let name = name.strip_prefix(b"\\").unwrap_or(name);
        let is = |c: &Class| c.lc_name.as_bytes().eq_ignore_ascii_case(name);
        if is(self) || self.interfaces.iter().any(|i| is(i)) {
            return true;
        }
        let mut c = self.parent.as_ref();
        while let Some(p) = c {
            if is(p) {
                return true;
            }
            c = p.parent.as_ref();
        }
        false
    }

    /// Finds a method by (any case) name.
    pub fn find_method(&self, name: &[u8]) -> Option<&Rc<Method>> {
        // The table is keyed by lower-case names: a name without capitals
        // is one lookup. One with capitals (`getName`, most method names
        // as written) was looked up as it is, missed, and was lower-cased
        // into a new allocation for a second lookup: it is lower-cased on
        // the stack and looked up once (the name as written only after a
        // miss).
        if !name.iter().any(u8::is_ascii_uppercase) {
            return self.methods.get(name);
        }
        let mut buf = [0u8; 64];
        let found = match buf.get_mut(..name.len()) {
            Some(dst) => {
                for (d, s) in dst.iter_mut().zip(name) {
                    *d = s.to_ascii_lowercase();
                }
                self.methods.get(&*dst)
            }
            None => self.methods.get(name.to_ascii_lowercase().as_slice()),
        };
        found.or_else(|| self.methods.get(name))
    }

    /// Finds a constant.
    /// Whether objects of the class run a destructor (`__destruct` or a
    /// native destruct hook).
    pub fn has_destructor(&self) -> bool {
        self.magic.destruct.is_some() || self.hooks.as_ref().is_some_and(|h| h.destruct.is_some())
    }

    pub fn find_const(&self, name: &[u8]) -> Option<&Rc<ClassConst>> {
        self.const_map.get(name).map(|&i| &self.consts[i])
    }

    /// Finds a static property.
    pub fn find_static(&self, name: &[u8]) -> Option<&StaticProp> {
        self.static_map.get(name).map(|&i| &self.static_props[i])
    }

    /// The method as a callable function.
    pub fn method_func(&self, name: &[u8]) -> Option<Func> {
        self.find_method(name).map(|m| m.func.clone())
    }

    /// The parent's name, if any.
    pub fn parent_name(&self) -> Option<&ZStr> {
        self.parent.as_ref().map(|p| &p.name)
    }

    /// Number of instance property slots.
    pub fn num_slots(&self) -> usize {
        self.props.len()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        name_map_with_capacity, ClassDecl, ClassKind, ConstDecl, ConstExpr, NameMap, OwnConstant,
    };
    use php_runtime::{Value, ZStr};

    #[test]
    fn name_maps_find_names_by_string_and_by_bytes() {
        let names = [
            "",
            "x",
            "getname",
            "__construct",
            "getdefaultsortkey",
            "mediawiki\\config\\serviceoptions\\assertrequiredoptions",
        ];
        let mut m: NameMap<usize> = name_map_with_capacity(names.len());
        for (i, n) in names.iter().enumerate() {
            m.insert(ZStr::from(*n), i);
        }
        for (i, n) in names.iter().enumerate() {
            assert_eq!(m.get(n.as_bytes()), Some(&i), "{n}");
            assert_eq!(m.get(&ZStr::new(n.as_bytes())), Some(&i), "{n}");
            assert!([ZStr::from(*n)]
                .into_iter()
                .collect::<super::NameSet>()
                .contains(n.as_bytes()));
        }
        assert_eq!(m.get(b"getnam".as_slice()), None);
        assert_eq!(m.get(b"getname\0".as_slice()), None);
    }

    /// An enum declaring `consts` (name, cases declared before it) and
    /// `cases` cases.
    fn enum_decl(consts: &[(&str, u32)], cases: usize) -> ClassDecl {
        ClassDecl {
            name: ZStr::from("E"),
            kind: ClassKind::Enum,
            flags: 0,
            parent: None,
            interfaces: Vec::new(),
            traits: Vec::new(),
            trait_rules: Vec::new(),
            consts: consts
                .iter()
                .map(|&(name, cases_before)| ConstDecl {
                    name: ZStr::from(name),
                    value: ConstExpr::Value(Value::Int(1)),
                    flags: 0,
                    ty: None,
                    doc_comment: None,
                    attributes: Vec::new(),
                    line: 1,
                    cases_before,
                })
                .collect(),
            props: Vec::new(),
            methods: Vec::new(),
            cases: (0..cases)
                .map(|i| (ZStr::from(format!("C{i}")), None, 1))
                .collect(),
            case_attributes: Vec::new(),
            case_doc_comments: Vec::new(),
            backing: None,
            attributes: Vec::new(),
            doc_comment: None,
            filename: ZStr::from("t.php"),
            line_start: 1,
            line_end: 1,
        }
    }

    #[test]
    fn own_constants_interleave_cases_in_declaration_order() {
        use OwnConstant::{Case, Const};
        // enum E { const X = 1; case C0; const Y = 2; case C1; }
        let d = enum_decl(&[("X", 0), ("Y", 1)], 2);
        assert_eq!(d.own_constants(), [Const(0), Case(0), Const(1), Case(1)]);
        // enum F { case C0; const X; case C1; const Y; const Z; case C2; }
        let d = enum_decl(&[("X", 1), ("Y", 2), ("Z", 2)], 3);
        assert_eq!(
            d.own_constants(),
            [Case(0), Const(0), Case(1), Const(1), Const(2), Case(2)]
        );
        // Only cases, only constants, and an out-of-range count.
        assert_eq!(enum_decl(&[], 2).own_constants(), [Case(0), Case(1)]);
        assert_eq!(enum_decl(&[("X", 0)], 0).own_constants(), [Const(0)]);
        assert_eq!(
            enum_decl(&[("X", 5)], 1).own_constants(),
            [Case(0), Const(0)]
        );
    }

    #[test]
    fn name_map_finds_keys_by_zstr_and_by_bytes() {
        let mut m: NameMap<usize> = NameMap::default();
        m.insert(ZStr::from("getvalue"), 1);
        m.insert(ZStr::from("__construct"), 2);
        assert_eq!(m.get(&ZStr::from("getvalue")), Some(&1));
        assert_eq!(m.get(b"getvalue".as_slice()), Some(&1));
        assert_eq!(m.get(b"__construct".as_slice()), Some(&2));
        assert_eq!(m.get(b"GetValue".as_slice()), None);
        assert_eq!(m[b"getvalue".as_slice()], 1);
    }

    #[test]
    fn presized_name_map_holds_its_entries_without_regrowing() {
        for n in [0usize, 1, 3, 4, 7, 8, 13, 32, 100] {
            let mut m: NameMap<usize> = name_map_with_capacity(n);
            let before = m.capacity();
            assert!(before >= n, "{n}: {before}");
            for i in 0..n {
                m.insert(ZStr::from(format!("member{i}")), i);
            }
            assert_eq!(m.capacity(), before, "regrew for {n} entries");
            assert_eq!(m.len(), n);
        }
    }
}

/// The `Iterator` and `IteratorAggregate` methods of a class, resolved
/// once per class: php-src's `zend_class_iterator_funcs`
/// (`ce->iterator_funcs_ptr->zf_current` & co., filled by
/// `zend_implement_iterator` / `zend_implement_aggregate` in
/// `Zend/zend_interfaces.c`), which `zend_user_it_*` calls without a
/// lookup by name. `foreach` over a user iterator called each of
/// `valid()`, `current()`, `key()` and `next()` by name, a hashed lookup
/// in the method table (about 160 instructions apiece) per element.
///
/// The methods of a linked class never change, so the table remembers
/// them for the classes iterated last, in a small per-thread table keyed
/// by the class: an entry holds the class and its methods weakly (it keeps
/// neither alive, and while it holds the class's allocation no other class
/// can take its address, so an address match is that class).
pub(crate) mod iter_funcs {
    use super::Class;
    use crate::func::Method;
    use std::cell::RefCell;
    use std::rc::{Rc, Weak};

    /// `Iterator::current()`.
    pub(crate) const CURRENT: usize = 0;
    /// `Iterator::key()`.
    pub(crate) const KEY: usize = 1;
    /// `Iterator::next()`.
    pub(crate) const NEXT: usize = 2;
    /// `Iterator::valid()`.
    pub(crate) const VALID: usize = 3;
    /// `Iterator::rewind()`.
    pub(crate) const REWIND: usize = 4;
    /// `IteratorAggregate::getIterator()`.
    pub(crate) const GET_ITERATOR: usize = 5;

    /// The method names as a script spells them (for a lookup by name),
    /// by slot.
    pub(crate) const NAMES: [&str; 6] =
        ["current", "key", "next", "valid", "rewind", "getIterator"];

    /// The lower-case keys of the method table, by slot.
    const KEYS: [&[u8]; 6] = [
        b"current",
        b"key",
        b"next",
        b"valid",
        b"rewind",
        b"getiterator",
    ];

    /// Classes remembered at a time (direct-mapped by address).
    const WAYS: usize = 16;

    /// One class's methods.
    struct Entry {
        class: Weak<Class>,
        methods: [Weak<Method>; 6],
    }

    thread_local! {
        static TABLE: RefCell<[Option<Entry>; WAYS]> = const { RefCell::new([const { None }; WAYS]) };
    }

    /// The method of `cls` in slot `which` (one of the constants above), as
    /// `cls.methods` holds it; `None` when the class has no such method or
    /// `which` is out of range (the caller then calls it by name).
    pub(crate) fn method(cls: &Rc<Class>, which: usize) -> Option<Rc<Method>> {
        let addr = Rc::as_ptr(cls);
        // Class entries are large allocations: the low bits carry little.
        let way = (addr as usize >> 8) % WAYS;
        TABLE
            .try_with(|t| {
                let mut t = t.try_borrow_mut().ok()?;
                let slot = t.get_mut(way)?;
                if !slot
                    .as_ref()
                    .is_some_and(|e| std::ptr::eq(e.class.as_ptr(), addr))
                {
                    *slot = Some(Entry {
                        class: Rc::downgrade(cls),
                        methods: KEYS
                            .map(|k| cls.methods.get(k).map_or_else(Weak::new, Rc::downgrade)),
                    });
                }
                slot.as_ref()?.methods.get(which)?.upgrade()
            })
            .ok()
            .flatten()
    }
}
