// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Classes: compiled declarations and linked runtime class entries.

use crate::few::Few;
use crate::func::{Fun, Func, Method};
pub use crate::name_map::{NameMap, NameQuery};
use crate::opcode::Code;
pub use crate::resetcell::ResetCell;
use crate::types::TypeDecl;
use php_runtime::{Value, ZStr};
use std::cell::{Cell, OnceCell, RefCell};
use std::fmt;
use std::rc::Rc;

/// A set of names.
pub type NameSet = std::collections::HashSet<ZStr, rustc_hash::FxBuildHasher>;

/// An empty [`NameMap`] that holds `capacity` entries without regrowing.
#[must_use]
pub fn name_map_with_capacity<V>(capacity: usize) -> NameMap<V> {
    NameMap::with_capacity(capacity)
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
    /// Instances carry boxed internal state (`object::set_internal`): an
    /// internal class that says so, and every class extending it (as
    /// `create_object` is inherited). Their blocks have room for the
    /// state's cell (`oflags::TAIL_ROOM`).
    pub const NATIVE_STATE: u32 = 1 << 17;
    /// A constant or the default of a property, of the class's own or an
    /// inherited one, is code and not a literal: the class's first instance
    /// and its first static access evaluate them all (what is left of
    /// `ZEND_ACC_CONSTANTS_UPDATED` when a class is linked).
    pub const HAS_CODE_DEFAULTS: u32 = 1 << 18;
    /// Every property an ancestor's code finds on the ancestor's own objects
    /// it finds in the same slot here, to be read and written alike: no
    /// class from the first user class of the line down to this one declares
    /// an inherited property again with hooks, another type, `readonly` or
    /// another set visibility, and none has native handlers. What a method
    /// found for its own class then holds for `$this` of this one
    /// (`zend_execute`'s `scope_slot`).
    pub const KEEPS_PROPS: u32 = 1 << 19;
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
    /// from source ([`AttributeSource`]).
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
    Code(crate::func::Handle<Code>),
    /// An internal class constant's value, computed when the constant is
    /// first read, as a `CONSTANT_AST` value is by
    /// `zend_update_class_constant`: a value only a library can give (say
    /// `ZipArchive::LIBZIP_VERSION`) loads that library then, not at
    /// startup. The function gives the same value at every call, and a
    /// value that lasts as C's does (a permanent interned string): it is
    /// computed outside the request's heap (`php_memlimit::persistent`).
    Native(fn() -> Value),
}

impl fmt::Debug for ConstExpr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConstExpr::Value(v) => write!(f, "Value({v:?})"),
            ConstExpr::Code(_) => f.write_str("Code"),
            ConstExpr::Native(_) => f.write_str("Native"),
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
    pub get: Option<Fun>,
    /// The `set` hook.
    pub set: Option<Fun>,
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
    pub func: Fun,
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
    /// The name in lower case, the class table's key.
    pub lc_name: ZStr,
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
    /// The class a request before linked from this declaration, kept for
    /// the next ones.
    pub(crate) kept: crate::classlink::KeptSlot,
}

impl ClassDecl {
    /// The declaration of an extension's trait with these properties (what
    /// linking copies into the classes that use it).
    #[must_use]
    pub fn of_trait(name: &str, props: Vec<PropDecl>) -> Self {
        ClassDecl {
            name: ZStr::from(name),
            lc_name: ZStr::from(name).to_ascii_lowercase(),
            kind: ClassKind::Trait,
            flags: cflags::TRAIT,
            parent: None,
            interfaces: Vec::new(),
            traits: Vec::new(),
            trait_rules: Vec::new(),
            consts: Vec::new(),
            props,
            methods: Vec::new(),
            cases: Vec::new(),
            case_attributes: Vec::new(),
            case_doc_comments: Vec::new(),
            backing: None,
            attributes: Vec::new(),
            doc_comment: None,
            filename: ZStr::from(""),
            line_start: 0,
            line_end: 0,
            kept: crate::classlink::KeptSlot::default(),
        }
    }

    /// The names of the classes that must be there to link this one, in the
    /// order they are fetched: the parent, the traits, the interfaces.
    pub(crate) fn dependencies(&self) -> impl Iterator<Item = &ZStr> {
        self.parent
            .iter()
            .chain(&self.traits)
            .chain(&self.interfaces)
    }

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
    pub attributes: Few<AttributeInfo>,
    /// Property hooks.
    pub hooks: Option<Rc<PropHooks>>,
}

/// 128 bytes with an `Rc`'s counts: a worker holds one for every property its
/// classes declare.
#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<PropInfo>() <= 112);

impl PropInfo {
    /// Whether reading the property is reading its slot: it has one, and no
    /// `get` hook (`zend_std_read_property`: with a `set` hook alone the
    /// backing value is read).
    pub fn reads_slot(&self) -> bool {
        !self.is_virtual() && self.hooks.as_ref().is_none_or(|h| h.get.is_none())
    }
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
    /// the property); may hold a `Value::Reference`. `Value::UNDEF` until
    /// the property's first access in the request gives it its default,
    /// and after it for a typed one that is uninitialized.
    pub cell: Rc<RefCell<Value>>,
    /// Default expression (evaluated on first use).
    pub default: Option<ConstExpr>,
    /// Whether the default has been evaluated (shared as `cell` is).
    pub initialized: Rc<StaticState>,
    /// Doc comment.
    pub doc_comment: Option<ZStr>,
}

impl StaticProp {
    /// What the slot holds until something is assigned when there is no
    /// default (`zend_declare_typed_property`): nothing (`IS_UNDEF`) for a
    /// typed property, which is uninitialized then, `null` for another.
    #[must_use]
    pub fn without_default(&self) -> Value {
        if self.ty.is_some() {
            Value::UNDEF
        } else {
            Value::Null
        }
    }
}

/// What is known of a static property's storage slot, shared with it.
#[derive(Debug, Default)]
pub struct StaticState {
    initialized: Cell<bool>,
    /// The request (the low bits of `Vm::request_id`) that listed the slot
    /// among what its end clears ([`crate::reset::Written`]).
    listed: Cell<u32>,
}

impl StaticState {
    /// The state of a slot whose default is evaluated (`initialized`) or
    /// not yet.
    #[must_use]
    pub const fn new(initialized: bool) -> Self {
        Self {
            initialized: Cell::new(initialized),
            listed: Cell::new(0),
        }
    }

    /// Whether the default has been evaluated.
    #[inline]
    #[must_use]
    pub fn get(&self) -> bool {
        self.initialized.get()
    }

    /// Says whether the default has been evaluated.
    #[inline]
    pub fn set(&self, initialized: bool) {
        self.initialized.set(initialized);
    }

    /// Notes that request `request` lists the slot; whether it had not yet.
    #[inline]
    pub(crate) fn list(&self, request: u64) -> bool {
        #[allow(clippy::cast_possible_truncation)] // told apart from the last few
        let request = request as u32;
        if self.listed.get() == request {
            return false;
        }
        self.listed.set(request);
        true
    }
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

/// Cached magic methods, in the order of their use ([`Class`] places the
/// first eight in one cache line).
#[derive(Clone, Debug, Default)]
#[repr(C)]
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
    /// Which of the traversal interfaces the class is an instance of,
    /// worked out on first use ([`Class::traversal`]).
    pub traversal: TraversalCache,
}

/// [`Magic::traversal`]: bits of [`traversal`], 0 until asked. A copy
/// starts empty (a `Magic` copied for another class must not carry this
/// one's answer).
#[derive(Debug, Default)]
pub struct TraversalCache(Cell<u8>);

impl Clone for TraversalCache {
    fn clone(&self) -> Self {
        Self::default()
    }
}

/// The bits of [`Class::traversal`].
pub mod traversal {
    /// The class was asked (set with the answer).
    pub const KNOWN: u8 = 1;
    /// An instance of `Traversable` (`ce->get_iterator` is set).
    pub const TRAVERSABLE: u8 = 1 << 1;
    /// An instance of `Iterator`.
    pub const ITERATOR: u8 = 1 << 2;
    /// An instance of `IteratorAggregate`.
    pub const AGGREGATE: u8 = 1 << 3;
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

/// The entries of [`ClassExtra::named`], one per name of [`NAMED_METHODS`],
/// each filled on first use.
type NamedMethods = [std::cell::OnceCell<Option<Rc<Method>>>; NAMED_METHODS.len()];

/// The entry of [`ClassExtra::named`] for `name` as an extension spells it.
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

/// What is left to do of `zend_update_class_constants()` for a class the
/// script cache keeps: most of its constants and defaults are literals, but
/// one look at each is a cache line, in every request.
#[derive(Debug)]
pub struct ClassUpdate {
    /// The places of the constants that may have to be evaluated.
    pub(crate) consts: Box<[u32]>,
    /// The properties' defaults, `Undef` for one that is none or is
    /// evaluated.
    pub(crate) values: Box<[Value]>,
    /// The places of the properties whose default is evaluated.
    pub(crate) props: Box<[u32]>,
    /// The places of the static properties whose default is evaluated. (One
    /// with a literal gets it at its first use, as in a class whose
    /// defaults last.)
    pub(crate) statics: Box<[u32]>,
}

impl ClassUpdate {
    /// Works out [`ClassExtra::update`] of `cls`, unless its link is not kept: at
    /// the end of a request that evaluated its defaults.
    pub(crate) fn keep(cls: &Class) {
        let kept = |d: &Rc<ClassDecl>| d.kept.is_some();
        let update = &cls.extra_mut().update;
        if update.get().is_none() && cls.decl.as_ref().is_some_and(kept) {
            let made = php_memlimit::persistent(|| Self::of(cls).map(Box::new));
            let _ = update.set(made);
        }
    }

    fn of(cls: &Class) -> Option<Self> {
        fn places<T>(of: &[T], is: impl Fn(&T) -> bool) -> Box<[u32]> {
            (0u32..)
                .zip(of)
                .filter(|(_, x)| is(x))
                .map(|(i, _)| i)
                .collect()
        }
        let literal = |pi: &Rc<PropInfo>| match &pi.default {
            Some(ConstExpr::Value(v)) if pi.ty.as_ref().is_none_or(|t| t.keeps_default(v)) => {
                Some(v.clone())
            }
            _ => None,
        };
        let values: Box<[Value]> = cls
            .props
            .iter()
            .map(|pi| Value::from_opt(literal(pi)))
            .collect();
        // (A counted literal would show its new holder.)
        if values.iter().any(Value::is_refcounted) {
            return None;
        }
        Some(Self {
            // (A literal without a type is the constant's value since the
            // class was linked.)
            consts: places(&cls.consts, |k| {
                !k.is_case && (k.ty.is_some() || matches!(k.expr, ConstExpr::Code(_)))
            }),
            props: places(&cls.props, |pi| {
                pi.default.is_some() && literal(pi).is_none()
            }),
            statics: places(&cls.static_props, |sp| {
                matches!(sp.default, Some(ConstExpr::Code(_)))
            }),
            values,
        })
    }
}

/// What requests write of a linked class, together: the rest of a [`Class`]
/// stays as linking left it, but for the values of its constants and static
/// properties, which have cells of their own. These words are read with the
/// class's name, for a class found by it and for `new`; [`ClassExtra`] has
/// the others.
#[derive(Debug, Default)]
#[repr(C)]
pub struct ClassState {
    /// The request (`Vm::cache_epoch`) in which the class was last seen in
    /// the class table under its own name: what a site that kept the class
    /// its literal named in an earlier request asks before it takes it
    /// (`zend_execute`'s `declared_now`). 0 when it left the table.
    pub declared_in: Cell<usize>,
    /// Borrow-free snapshot of [`ClassExtra::defaults`]
    /// ([`Class::defaults_raw`]).
    defaults_at: Cell<DefaultsAt>,
    /// What `new` does with the constructor ([`Class::new_ctor`]), once
    /// worked out; `NEW_UNKNOWN` before. A `new` reads the class's first
    /// line and the constructor's op array, and not the three blocks
    /// between them.
    new_with: Cell<usize>,
}

/// What requests write of a linked class and many a class never has: made
/// when it is first written ([`Class::extra_mut`]).
#[derive(Debug, Default)]
pub struct ClassExtra {
    /// Default slot values, resolved on first instantiation.
    pub defaults: ResetCell<Option<Vec<Value>>>,
    /// What each request has to evaluate of a class whose defaults do not
    /// last, worked out once ([`ClassUpdate::keep`]).
    pub update: OnceCell<Option<Box<ClassUpdate>>>,
    /// Enum case objects by name.
    pub enum_cases: ResetCell<NameMap<Value>>,
    /// The request (`Vm::cache_epoch`) in which the backing values of all
    /// cases were checked and every case has its object
    /// (`ZEND_ACC_CONSTANTS_UPDATED` of a backed enum).
    pub cases_at: Cell<usize>,
    /// The methods in php-src's `function_table` order, for reflection
    /// (`reflection::order::methods`), worked out on first use: the
    /// methods of a class never change once it is linked, and the order
    /// was otherwise worked out again, the parents' included, for each
    /// `ReflectionClass::getMethods()`.
    pub reflection_methods: OnceCell<Rc<[Rc<Method>]>>,
    /// The class's user `ArrayAccess` methods, worked out on first use
    /// ([`Class::user_array_access`]).
    array_access: OnceCell<Option<ArrayAccessFns>>,
    /// The methods extensions call by name over and over (SPL's
    /// iterators), worked out on first use ([`Class::named_method`]).
    named: OnceCell<Box<NamedMethods>>,
}

/// A linked class.
#[repr(C)]
pub struct Class {
    // What an allocation holds from its start on (after the counts of the
    // `Rc`, 16 bytes) is read together, a cache line at a time: a class
    // found by its name and instantiated;
    /// Name (case preserved).
    pub name: ZStr,
    /// What requests write of it and is read with the name.
    pub state: ClassState,
    /// Flags (`cflags`).
    pub flags: u32,
    /// Internal class kind.
    pub internal: InternalKind,
    /// Whether an abstract method or abstract property hook makes the
    /// class abstract (`ZEND_ACC_IMPLICIT_ABSTRACT_CLASS`), worked out on
    /// first use: php-src keeps it as a flag set while linking, and
    /// `ReflectionClass::isAbstract()` scanned every method of the class
    /// (its parents' included) on each call.
    pub implicit_abstract: OnceCell<bool>,
    /// [`Self::has_destructor`], once asked.
    pub destructor: OnceCell<bool>,
    /// Whether `state` is in the thread's table, at the number `state.declared_in` has.
    pub by_number: Cell<bool>,
    // a method looked up;
    /// Parent class.
    pub parent: Option<Rc<Class>>,
    /// Native object handlers (inherited).
    pub hooks: Option<Rc<crate::ext::ClassHooks>>,
    /// Methods by lower-case name.
    pub methods: NameMap<Rc<Method>>,
    /// The compiled declaration (user classes).
    pub decl: Option<Rc<ClassDecl>>,
    // a property looked up;
    /// Properties accessible by name from this class's scope.
    pub prop_map: NameMap<Rc<PropInfo>>,
    /// Instance property infos in slot order (inherited private ones
    /// included).
    pub props: Vec<Rc<PropInfo>>,
    // the methods the engine calls (the constructor, the destructor);
    /// Magic methods.
    pub magic: Magic,
    /// Lower-case name.
    pub lc_name: ZStr,
    // and what fewer ask for.
    /// All interfaces implemented (direct and inherited), each once.
    pub interfaces: Vec<Rc<Class>>,
    /// Names of directly used traits.
    pub traits: Vec<Rc<Class>>,
    /// Constants in declaration order (inherited ones included).
    pub consts: Vec<Rc<ClassConst>>,
    /// Constant lookup: index into `consts`.
    pub const_map: NameMap<usize>,
    /// Static properties.
    pub static_props: Vec<StaticProp>,
    /// Static property lookup: index into `static_props`.
    pub static_map: NameMap<usize>,
    /// Method order (lower-case names) for `get_class_methods`.
    pub method_order: Vec<ZStr>,
    /// The rest of what requests write of it ([`Self::extra`]).
    pub extra: OnceCell<Box<ClassExtra>>,
    /// Enum backing type mask.
    pub backing: Option<u32>,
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
}

/// The cache lines [`Class`]'s fields are declared for.
#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(std::mem::offset_of!(Class, state) == 8);
    assert!(std::mem::size_of::<ClassState>() == 32);
    assert!(std::mem::offset_of!(Class, parent) == 64 - 16);
    assert!(std::mem::offset_of!(Class, prop_map) == 128 - 16);
    assert!(std::mem::offset_of!(Class, props) == 168 - 16);
    assert!(std::mem::offset_of!(Class, magic) == 192 - 16);
};

impl fmt::Debug for Class {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Class({})", self.name)
    }
}

/// [`Class::defaults_raw`]'s answer as the class keeps it, in two words.
#[derive(Clone, Copy, Debug)]
pub struct DefaultsAt {
    first: *const Value,
    len: u32,
    all_plain: bool,
    /// Whether they are the same in every request, and stay
    /// ([`Class::defaults_last`]).
    last: bool,
}

impl Default for DefaultsAt {
    fn default() -> Self {
        DefaultsAt {
            first: std::ptr::null(),
            len: 0,
            all_plain: false,
            last: false,
        }
    }
}

/// [`ClassState::new_with`]: not worked out yet.
const NEW_UNKNOWN: usize = 0;
/// `new` is the general handler's: the class cannot be instantiated, is
/// built in or has handlers, or its constructor is not a public method of
/// a user's.
pub(crate) const NEW_GENERAL: usize = 1;
/// The class has no constructor.
pub(crate) const NEW_BARE: usize = 2;

thread_local! {
    static STATES: Cell<*mut ClassState> = const { Cell::new(std::ptr::null_mut()) };
}

impl Class {
    /// What requests write of it and is read with its name.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a load and a test, three loads
    pub fn state(&self) -> &ClassState {
        if self.by_number.get() {
            // SAFETY: a number of the table, which stays.
            unsafe { &*STATES.get().add(self.state.declared_in.get()) }
        } else {
            &self.state
        }
    }

    /// Moves the state to the table.
    pub(crate) fn give_number(&self, number: u32) {
        if self.by_number.get() || number >= crate::class_table::KEPT_NUMBERS {
            return;
        }
        if STATES.get().is_null() {
            // SAFETY: new memory, all zeros, which is a state of nothing.
            let at = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    crate::class_table::KEPT_NUMBERS as usize * size_of::<ClassState>(),
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
                    -1,
                    0,
                )
            };
            assert!(at != libc::MAP_FAILED);
            STATES.set(at.cast());
        }
        // SAFETY: the place of this number is the class's alone.
        let to = unsafe { &*STATES.get().add(number as usize) };
        to.declared_in.set(self.state.declared_in.get());
        to.defaults_at.set(self.state.defaults_at.get());
        to.new_with.set(self.state.new_with.get());
        self.state.declared_in.set(number as usize);
        self.by_number.set(true);
    }

    /// What requests write of the class apart from its [`ClassState`], if any
    /// was: read only.
    #[inline]
    pub fn extra(&self) -> Option<&ClassExtra> {
        self.extra.get().map(|x| &**x)
    }

    /// [`Self::extra`], to write to.
    #[inline]
    pub fn extra_mut(&self) -> &ClassExtra {
        self.extra.get_or_init(Self::make_extra)
    }

    /// (It lives as long as the class and is no memory of the request, as in
    /// C, where these are fields of the class.)
    #[cold]
    #[inline(never)]
    fn make_extra() -> Box<ClassExtra> {
        crate::kept_heap::with_its_owner(|| php_memlimit::persistent(Box::default))
    }

    /// For a copy of the class: its evaluated defaults and enum cases.
    #[must_use]
    pub fn copied_extra(&self) -> OnceCell<Box<ClassExtra>> {
        self.extra().map_or_else(OnceCell::new, |x| {
            OnceCell::from(Box::new(ClassExtra {
                defaults: ResetCell::new(x.defaults.borrow().clone()),
                enum_cases: ResetCell::new(x.enum_cases.borrow().clone()),
                ..ClassExtra::default()
            }))
        })
    }

    /// Whether the cases of a backed enum were checked and made in the
    /// request `epoch`.
    #[inline]
    pub(crate) fn has_cases_of(&self, epoch: usize) -> bool {
        self.extra().is_some_and(|x| x.cases_at.get() == epoch)
    }

    /// Whether the class has evaluated defaults.
    #[must_use]
    pub fn has_defaults(&self) -> bool {
        self.extra().is_some_and(|x| x.defaults.borrow().is_some())
    }

    /// Whether its evaluated defaults are the same in every request, and stay
    /// (`ZEND_ACC_CONSTANTS_UPDATED` of a class the script cache keeps):
    /// see [`Vm::class_defaults`](crate::Vm).
    #[inline]
    pub(crate) fn defaults_last(&self) -> bool {
        self.state().defaults_at.get().last
    }

    pub(crate) fn set_defaults_last(&self, last: bool) {
        self.state().defaults_at.set(DefaultsAt {
            last,
            ..self.state().defaults_at.get()
        });
    }

    /// Borrow-free snapshot of [`ClassExtra::defaults`]: the first value, null
    /// until they are evaluated (dangling when there are none), how many,
    /// and whether every one is non-refcounted, so that the slots of a new
    /// object are a plain copy.
    #[inline(always)]
    #[allow(clippy::inline_always)] // three loads of one line
    pub(crate) fn defaults_raw(&self) -> (*const Value, usize, bool) {
        let d = self.state().defaults_at.get();
        (d.first, d.len as usize, d.all_plain)
    }

    /// What `ZEND_NEW` does after making the object of a class whose
    /// defaults are evaluated: [`NEW_BARE`], [`NEW_GENERAL`], or call the
    /// constructor whose op array is at the address (it lives as long as
    /// the class, which holds the method).
    #[inline(always)]
    #[allow(clippy::inline_always)] // a load and a test
    pub(crate) fn new_ctor(&self) -> usize {
        match self.state().new_with.get() {
            NEW_UNKNOWN => self.find_new_ctor(),
            with => with,
        }
    }

    /// Whether the properties of the class's objects are the standard
    /// handlers' (`zend_std_read_property()` and the others): it has no
    /// native handlers, or none for properties (`DateTime`, `SplFileInfo`).
    #[inline]
    pub(crate) fn std_props(&self) -> bool {
        self.hooks.as_ref().is_none_or(|h| h.std_props())
    }

    /// [`Self::new_ctor`] the first time.
    #[cold]
    #[inline(never)]
    fn find_new_ctor(&self) -> usize {
        let with = if self.flags & crate::props::NOT_INSTANTIABLE != 0
            || self.internal != InternalKind::None
            || self.hooks.is_some()
        {
            NEW_GENERAL
        } else {
            match &self.magic.construct {
                None => NEW_BARE,
                Some(m) if m.visibility() == crate::func::flags::PUBLIC && !m.is_static() => {
                    match &m.func {
                        Func::User(u) => match u.zend_op_array() {
                            Some(oa) => std::ptr::from_ref(oa) as usize,
                            // (Not on C's ops yet: asked again.)
                            None => return NEW_GENERAL,
                        },
                        Func::Builtin(_) => NEW_GENERAL,
                    }
                }
                Some(_) => NEW_GENERAL,
            }
        };
        self.state().new_with.set(with);
        with
    }

    /// Refreshes [`Self::defaults_raw`] from [`ClassExtra::defaults`].
    #[inline]
    pub(crate) fn sync_defaults_raw(&self) {
        let d = self.extra().map(|x| x.defaults.borrow());
        if let Some(v) = d.as_ref().and_then(|d| d.as_deref()) {
            let ptr = if v.is_empty() {
                std::ptr::NonNull::<Value>::dangling().as_ptr()
            } else {
                v.as_ptr()
            };
            // (Never of a class with `NATIVE_STATE`: see
            // `object::new_object_from_defaults_fast`.)
            let all_plain =
                self.flags & cflags::NATIVE_STATE == 0 && v.iter().all(|x| !x.is_refcounted());
            // (No class has 2^32 properties.)
            let len = u32::try_from(v.len()).unwrap_or(u32::MAX);
            self.set_defaults_at(ptr, len, all_plain);
        } else {
            self.set_defaults_at(std::ptr::null(), 0, false);
        }
    }

    /// Clears [`Self::defaults_raw`] when [`ClassExtra::defaults`] is cleared.
    #[inline]
    pub(crate) fn clear_defaults_raw(&self) {
        if !self.defaults_raw().0.is_null() {
            self.set_defaults_at(std::ptr::null(), 0, false);
        }
    }

    fn set_defaults_at(&self, first: *const Value, len: u32, all_plain: bool) {
        self.state().defaults_at.set(DefaultsAt {
            first,
            len,
            all_plain,
            ..self.state().defaults_at.get()
        });
    }

    /// Whether this is an interface.
    pub fn is_interface(&self) -> bool {
        self.flags & cflags::INTERFACE != 0
    }
    /// Whether the constants and defaults of the class are still to be
    /// evaluated before a static property is accessed (no
    /// `ZEND_ACC_CONSTANTS_UPDATED`; a class of literals never asks).
    #[inline]
    pub(crate) fn awaits_update(&self) -> bool {
        self.flags & cflags::HAS_CODE_DEFAULTS != 0 && !self.has_defaults()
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
    /// ([`ClassExtra::array_access`]): `None` when it does not implement
    /// `ArrayAccess` or has an internal ancestor (whose dimension handlers
    /// are its own). A class's methods and ancestors are fixed once it is
    /// linked, so the answer is worked out once, where every dimension of
    /// its objects tested the interface by name and walked its parents.
    #[inline]
    pub fn user_array_access(self: &Rc<Class>) -> Option<&ArrayAccessFns> {
        self.extra_mut()
            .array_access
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
                Some(ArrayAccessFns {
                    get: user("offsetget"),
                    set: user("offsetset"),
                    exists: user("offsetexists"),
                })
            })
            .as_ref()
    }

    /// The method `name` of the class, for one of the names extensions
    /// call by name on every element ([`NAMED_METHODS`]): looked up once
    /// per class (the table does not change once the class is linked).
    /// `None` for any other name, and for a name the class has no method
    /// for: the caller looks it up as before (`__call` and its errors).
    #[inline]
    pub fn named_method(&self, name: &str) -> Option<&Rc<Method>> {
        let slot = named_slot(name)?;
        let cell = self.extra_mut().named.get_or_init(Box::default).get(slot)?;
        debug_assert_eq!(NAMED_METHODS.get(slot), Some(&name));
        cell.get_or_init(|| crate::call::class_method_lc(self, name))
            .as_ref()
    }

    /// Which of `Traversable`, `Iterator` and `IteratorAggregate` the
    /// class is an instance of ([`traversal`] bits), asked of its names
    /// once: `foreach` asks at every loop over an object
    /// (`zend_class_entry.get_iterator` and `iterator_funcs_ptr` answer
    /// it in C).
    #[inline]
    pub fn traversal(self: &Rc<Class>) -> u8 {
        let known = self.magic.traversal.0.get();
        if known != 0 {
            return known;
        }
        self.traversal_asked()
    }

    #[cold]
    fn traversal_asked(self: &Rc<Class>) -> u8 {
        let mut bits = traversal::KNOWN;
        for (lc, bit) in [
            (&b"traversable"[..], traversal::TRAVERSABLE),
            (b"iterator", traversal::ITERATOR),
            (b"iteratoraggregate", traversal::AGGREGATE),
        ] {
            if self.instance_of_name(lc) {
                bits |= bit;
            }
        }
        self.magic.traversal.0.set(bits);
        bits
    }

    /// Whether the class is an instance of `Traversable`.
    #[inline]
    pub fn is_traversable(self: &Rc<Class>) -> bool {
        self.traversal() & traversal::TRAVERSABLE != 0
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
        // The table is keyed by lower-case names: one lookup, of the name
        // lower-cased on the stack (the name as written only after a miss).
        crate::classlink::with_lc(name, |lc| self.methods.get(lc)).or_else(|| {
            if name.iter().any(u8::is_ascii_uppercase) {
                self.methods.get(name)
            } else {
                None
            }
        })
    }

    /// Finds a constant.
    /// Whether objects of the class run a destructor (`__destruct` or a
    /// native destruct hook).
    #[inline(always)]
    #[allow(clippy::inline_always)] // a byte of the class's first line, at every object's release
    pub fn has_destructor(&self) -> bool {
        match self.destructor.get() {
            Some(has) => *has,
            None => self.find_destructor(),
        }
    }

    /// [`Self::has_destructor`] the first time: a class's methods and
    /// handlers are what they are once it has instances.
    #[cold]
    #[inline(never)]
    fn find_destructor(&self) -> bool {
        let has = self.magic.destruct.is_some()
            || self.hooks.as_ref().is_some_and(|h| h.destruct.is_some());
        *self.destructor.get_or_init(|| has)
    }

    pub fn find_const<Q: NameQuery + ?Sized>(&self, name: &Q) -> Option<&Rc<ClassConst>> {
        self.const_map.get(name).map(|&i| &self.consts[i])
    }

    /// Finds a static property.
    pub fn find_static<Q: NameQuery + ?Sized>(&self, name: &Q) -> Option<&StaticProp> {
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
            lc_name: ZStr::from("e"),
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
            kept: crate::classlink::KeptSlot::default(),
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
