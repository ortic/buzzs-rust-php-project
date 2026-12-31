// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Compiled metadata and runtime containers for PHP op arrays.
//!
//! Executable instructions live in [`crate::zend_execute::OpArray`] on
//! [`Code::zend`]. This module holds the shared parameter/static/declaration
//! metadata ([`OpArray`], [`Code`], [`DeclTable`], [`ParamInfo`],
//! [`StaticVarDecl`]) and the small runtime mode enums ([`CastKind`],
//! [`FetchMode`], [`IncludeKind`], [`ClassSpec`], [`type_mask`]).

use crate::bytecode_cache::body::OpArraySlot;
use crate::few::Few;
use crate::func::Handle;
use crate::types::TypeDecl;
use php_runtime::{Value, ZStr};
use std::cell::Cell;
use std::rc::Rc;

/// Relative class reference resolved at runtime (`self`, `parent`, `static`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClassSpec {
    /// `self`
    SelfClass,
    /// `parent`
    Parent,
    /// `static`
    Static,
}

/// Cast kinds (`ZEND_CAST`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CastKind {
    /// `(int)`
    Int,
    /// `(float)`
    Float,
    /// `(string)`
    String,
    /// `(array)`
    Array,
    /// `(object)`
    Object,
    /// `(bool)`
    Bool,
    /// `(unset)` — evaluates to null.
    Null,
}

/// Fetch modes for reading a property or dimension.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FetchMode {
    /// Normal read, emitting "Undefined ..." warnings.
    Read,
    /// Silent read (`??`, `isset`).
    Is,
    /// `list()` element fetch (non-arrays give `null` silently).
    List,
}

/// `include`-like constructs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IncludeKind {
    /// `include`
    Include,
    /// `include_once`
    IncludeOnce,
    /// `require`
    Require,
    /// `require_once`
    RequireOnce,
    /// `eval`
    Eval,
}

/// Type check bitmasks (`zend_compile_func_typecheck`'s `1 << IS_*` masks,
/// one bit per PHP type).
pub mod type_mask {
    /// `null`
    pub const NULL: u8 = 1 << 0;
    /// `false` and `true`
    pub const BOOL: u8 = 1 << 1;
    /// `int`
    pub const INT: u8 = 1 << 2;
    /// `float`
    pub const FLOAT: u8 = 1 << 3;
    /// `string`
    pub const STRING: u8 = 1 << 4;
    /// `array`
    pub const ARRAY: u8 = 1 << 5;
    /// `object`
    pub const OBJECT: u8 = 1 << 6;
    /// `resource` (alone, a closed resource does not match: `is_resource`)
    pub const RESOURCE: u8 = 1 << 7;
    /// `is_scalar()`
    pub const SCALAR: u8 = BOOL | INT | FLOAT | STRING;

    /// Each type code's bit (`IS_UNDEF` reads as `null`; a resource and a
    /// reference are tested apart).
    const BITS: [u8; 11] = [
        NULL, NULL, BOOL, BOOL, INT, FLOAT, STRING, ARRAY, OBJECT, RESOURCE, 0,
    ];

    /// Whether `v` (dereferenced) has one of the types in `mask`
    /// (`ZEND_TYPE_CHECK`).
    #[inline]
    pub fn matches(mask: u8, v: &php_runtime::Value) -> bool {
        use php_runtime::{ty, Kind};
        match v.ty() {
            ty::RESOURCE => {
                mask & RESOURCE != 0
                    && (mask != RESOURCE || matches!(v.kind(), Kind::Resource(r) if !r.is_closed()))
            }
            ty::REFERENCE => match v.kind() {
                Kind::Reference(r) => matches(mask, &php_runtime::PhpRef::borrow(r)),
                _ => false,
            },
            t => BITS[usize::from(t)] & mask != 0,
        }
    }
}

/// Bit in [`ParamInfo::promote`] of native parameters declared
/// `@prefer-ref` (`ZEND_ARG_SEND_PREFER_REF`): sent by reference when the
/// argument is a variable, by value otherwise.
pub const PREFER_REF: u32 = 1 << 31;

/// Bit in [`ParamInfo::promote`] of native parameters declared
/// `@unchecked`: the type is arginfo only (Reflection, inheritance checks);
/// the handler parses the argument itself.
pub const UNCHECKED_TYPE: u32 = 1 << 30;

/// Bit in [`ParamInfo::promote`] of native parameters declared
/// `@zpp-number float $x`.
pub const ZPP_NUMBER: u32 = 1 << 29;

/// Bit in [`ParamInfo::promote`] of native parameters declared
/// `@zpp-not-null ?string $x`.
pub const ZPP_NOT_NULL: u32 = 1 << 28;

/// Bit in [`ParamInfo::promote`] of native parameters declared
/// `@zpp-object A|B|string|null $x`.
pub const ZPP_OBJECT: u32 = 1 << 25;

/// `@self-counted`: required in the arginfo (Reflection shows it
/// `<required>`), but the handler checks the argument count itself.
pub const SELF_COUNTED: u32 = 1 << 27;

/// `@named mixed ...$args`: a variadic parameter that takes named arguments
/// too (`Z_PARAM_VARIADIC_WITH_NAMED`). Any other one refuses them.
pub const NAMED_VARIADIC: u32 = 1 << 26;

/// The [`ParamInfo::promote`] bits that mark native parameters rather than
/// constructor promotion.
pub const NATIVE_PARAM_BITS: u32 = PREFER_REF
    | UNCHECKED_TYPE
    | ZPP_NUMBER
    | ZPP_NOT_NULL
    | ZPP_OBJECT
    | SELF_COUNTED
    | NAMED_VARIADIC;

/// Information about one declared parameter.
#[derive(Clone, Debug)]
#[allow(clippy::struct_excessive_bools)] // mirrors `zend_arg_info`'s independent flags
pub struct ParamInfo {
    /// Name without `$`.
    pub name: ZStr,
    /// By-reference parameter.
    pub by_ref: bool,
    /// Variadic parameter.
    pub variadic: bool,
    /// Declared type.
    pub ty: Option<TypeDecl>,
    /// Whether a default exists (optional parameter).
    pub has_default: bool,
    /// Default value as source text for messages/reflection.
    pub default_text: Option<ZStr>,
    /// Constructor promotion flags (0 if not promoted).
    pub promote: u32,
    /// `#[SensitiveParameter]`
    pub sensitive: bool,
    /// Default value expression (for Reflection).
    pub default_expr: Option<crate::few::One<crate::class::ConstExpr>>,
    /// Doc comment captured at compile time (`arg_info->doc_comment`).
    pub doc_comment: Option<ZStr>,
    /// Attributes.
    pub attributes: Few<crate::class::AttributeInfo>,
}

impl ParamInfo {
    /// [`ParamInfo::default_text`] as text, which it is.
    #[must_use]
    pub fn default_text(&self) -> Option<&str> {
        let text = self.default_text.as_ref()?;
        Some(std::str::from_utf8(text.as_bytes()).unwrap_or_default())
    }

    /// The type a `@zpp-object` parameter ([`ZPP_OBJECT`]) is parsed with:
    /// its classes become `object`. `None` for other parameters.
    #[must_use]
    pub fn zpp_object_type(&self) -> Option<TypeDecl> {
        let ty = self.ty.as_ref()?;
        (self.promote & ZPP_OBJECT != 0).then(|| TypeDecl {
            mask: ty.mask | crate::types::mask::OBJECT,
            ..TypeDecl::default()
        })
    }

    /// The type the parameter's arginfo declares: [`ParamInfo::ty`] unless a
    /// `@zpp-*` marker ([`ZPP_NUMBER`], [`ZPP_NOT_NULL`]) made the two differ.
    pub fn arginfo_type(&self) -> Option<std::borrow::Cow<'_, TypeDecl>> {
        let ty = self.ty.as_ref()?;
        if self.promote & (ZPP_NUMBER | ZPP_NOT_NULL) == 0 {
            return Some(std::borrow::Cow::Borrowed(ty));
        }
        let mut declared = ty.clone();
        if self.promote & ZPP_NUMBER != 0 {
            declared.mask &= !crate::types::mask::LONG;
        }
        if self.promote & ZPP_NOT_NULL != 0 {
            declared.mask |= crate::types::mask::NULL;
        }
        Some(std::borrow::Cow::Owned(declared))
    }
}

/// One `static $name = init;` declaration ([`OpArray::static_vars`]).
#[derive(Clone, Debug, Default)]
pub struct StaticVarDecl {
    /// Variable name without `$`.
    pub name: ZStr,
    /// The initial value when the initializer is a constant, else `None`.
    pub init: Option<Value>,
}

/// Compiled code host: shared [`OpArray`] metadata plus the executable
/// [`crate::zend_execute::OpArray`] on C's ops (`zend`).
#[derive(Debug, Default)]
pub struct Code {
    /// The compiled metadata.
    data: Handle<OpArray>,
    /// The request (`Vm::request_id`) in which the function of this code
    /// was given something to hold between calls (a static variable bound,
    /// a closure cached), 0 since that was dropped: the functions without
    /// the mark are not looked at, nor written, when a request ends or a
    /// unit is cleared.
    used: Cell<u64>,
    /// The function's op array on C's ops (`zend_execute::OpArray`).
    pub(crate) zend: OpArraySlot,
    /// A trait method's copy in a class using the trait
    /// (`zend_add_trait_method`): the code the trait declared, and the
    /// lower-case name of the class, its op array's scope.
    trait_origin: Option<Box<(Handle<Code>, ZStr)>>,
}

impl Code {
    /// `data` as this thread's code.
    #[must_use]
    pub fn new(data: OpArray) -> Handle<Self> {
        Self::shared(Handle::new(data))
    }

    /// `data`, already shared, as this thread's code.
    #[must_use]
    pub fn shared(data: Handle<OpArray>) -> Handle<Self> {
        Self::with_origin(data, None)
    }

    fn with_origin(
        data: Handle<OpArray>,
        trait_origin: Option<Box<(Handle<Code>, ZStr)>>,
    ) -> Handle<Self> {
        Handle::new(Self {
            data,
            used: Cell::new(0),
            zend: OpArraySlot::default(),
            trait_origin,
        })
    }

    /// `data` with its op array on C's ops, as the script cache reads it.
    pub(crate) fn with_ops(data: OpArray, zend: OpArraySlot) -> Handle<Self> {
        Handle::new(Self {
            data: Handle::new(data),
            used: Cell::new(0),
            zend,
            trait_origin: None,
        })
    }

    /// The code of a trait method copied into the class `scope_lc` names
    /// (`zend_add_trait_method`).
    #[must_use]
    pub(crate) fn trait_copy(origin: &Handle<Code>, scope_lc: &ZStr) -> Handle<Self> {
        let root = origin
            .trait_origin
            .as_ref()
            .map_or(origin, |o| &o.0)
            .clone();
        Self::with_origin(
            origin.data.clone(),
            Some(Box::new((root, scope_lc.clone()))),
        )
    }

    /// Whether two codes share the same underlying compiled code (a trait
    /// method and its copies).
    #[must_use]
    pub(crate) fn same_ops(&self, other: &Code) -> bool {
        Handle::ptr_eq(&self.data, &other.data)
    }

    /// The op array on C's ops of the function `owner` whose code this is:
    /// its own, or a trait method copy's, made from the trait's the first time.
    /// Inline: the op array is there but the first time a trait method's
    /// copy runs (`new` reads its constructor's on every call).
    #[inline]
    pub(crate) fn zend_op_array_of(
        &self,
        owner: *const crate::func::UserFunction,
    ) -> Option<&crate::zend_execute::OpArray> {
        if let Some(oa) = self.zend.get() {
            return Some(oa);
        }
        self.trait_op_array(owner)
    }

    /// [`Code::zend_op_array_of`] of a trait method's copy not made yet.
    #[cold]
    #[inline(never)]
    fn trait_op_array(
        &self,
        owner: *const crate::func::UserFunction,
    ) -> Option<&crate::zend_execute::OpArray> {
        let (root, scope_lc) = self.trait_origin.as_deref()?;
        let base = root.zend.get()?;
        let copy = crate::kept_heap::with_its_owner(|| {
            crate::zend_execute::trait_method_op_array(base, scope_lc, owner)
        });
        let _ = self.zend.set(copy);
        self.zend.get()
    }

    /// Marks the code's function as holding something between calls since
    /// request `request`; whether that request had not marked it yet.
    #[inline(always)]
    #[allow(clippy::inline_always)]
    pub(crate) fn mark_used(&self, request: u64) -> bool {
        if self.used.get() == request {
            return false;
        }
        self.used.set(request);
        true
    }

    /// Whether the code's function may hold something between calls.
    #[inline]
    pub(crate) fn was_used(&self) -> bool {
        self.used.get() != 0
    }

    /// The code's function holds nothing any more.
    #[inline]
    pub(crate) fn clear_mark(&self) {
        self.used.set(0);
    }

    /// Whether the code has its op array on C's ops.
    #[must_use]
    pub fn has_zend_op_array(&self) -> bool {
        self.zend.is_set()
    }

    /// Returns the attached op array on C's ops, if present.
    #[must_use]
    pub fn zend_op_array(&self) -> Option<&crate::zend_execute::OpArray> {
        self.zend.get()
    }

    /// Clears the run-time caches so the code carries no request state.
    pub fn clear_runtime_caches(&self) {
        self.clear_caches(false);
    }

    /// [`Code::clear_runtime_caches`].
    pub(crate) fn clear_caches(&self, keep_marked: bool) {
        self.data.clear_runtime_caches();
        if self.was_used() && !keep_marked {
            self.clear_mark();
        }
    }

    /// The compiled metadata to change, while nothing else holds it.
    pub fn data_mut(&mut self) -> Option<&mut OpArray> {
        Handle::get_mut(&mut self.data)
    }
}

impl std::ops::Deref for Code {
    type Target = OpArray;

    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn deref(&self) -> &OpArray {
        &self.data
    }
}

/// Shared metadata of a compiled function body, file, or `eval`.
#[derive(Debug, Default)]
pub struct OpArray {
    /// Names of compiled variables.
    pub cv_names: Few<ZStr>,
    /// Number of `static` variables.
    pub num_statics: u32,
    /// The `static` variable declarations, indexed by slot.
    pub static_vars: Few<StaticVarDecl>,
    /// The file the code comes from.
    pub filename: ZStr,
    /// `declare(strict_types=1)`.
    pub strict_types: bool,
    /// The functions, closures, classes and constant attributes declared by
    /// this code (`dynamic_func_defs`).
    pub decls: Handle<DeclTable>,
    /// [`OpArray::cv_named`]'s index of `cv_names`.
    pub(crate) cv_index: std::cell::OnceCell<Box<rustc_hash::FxHashMap<ZStr, u32>>>,
}

impl OpArray {
    /// The compiled variable named `name` (its first, should a name repeat).
    #[must_use]
    pub fn cv_named(&self, name: &[u8]) -> Option<u32> {
        if self.cv_names.len() <= 8 {
            return self
                .cv_names
                .iter()
                .position(|n| n.as_bytes() == name)
                .and_then(|i| u32::try_from(i).ok());
        }
        self.cv_index
            .get_or_init(|| {
                php_memlimit::persistent(|| {
                    let mut m = rustc_hash::FxHashMap::default();
                    m.reserve(self.cv_names.len());
                    for (i, n) in self.cv_names.iter().enumerate() {
                        if let Ok(i) = u32::try_from(i) {
                            m.entry(n.clone()).or_insert(i);
                        }
                    }
                    Box::new(m)
                })
            })
            .get(name)
            .copied()
    }

    /// [`OpArray::cv_named`] for a name held as a [`ZStr`].
    #[must_use]
    pub fn cv_named_str(&self, name: &ZStr) -> Option<u32> {
        if self.cv_names.len() <= 8 {
            return self
                .cv_names
                .iter()
                .position(|n| n == name)
                .and_then(|i| u32::try_from(i).ok());
        }
        if let Some(index) = self.cv_index.get() {
            return index.get(name).copied();
        }
        self.cv_named(name.as_bytes())
    }

    /// Clears run-time caches so this op array carries no request state.
    pub fn clear_runtime_caches(&self) {
        crate::func::bump_func_table_version();
    }
}

/// A list that gets its elements once, with [`fill`](Self::fill), and is
/// empty until then: a table read back is named before its functions are
/// read. (One word, and looking at it writes nothing.)
#[derive(Debug)]
pub struct Filled<T>(std::cell::OnceCell<Few<T>>);

impl<T> Default for Filled<T> {
    fn default() -> Self {
        Filled(std::cell::OnceCell::new())
    }
}

impl<T> Filled<T> {
    /// Gives the list its elements.
    ///
    /// # Panics
    /// When it has some.
    pub fn fill(&self, elements: Vec<T>) {
        if !elements.is_empty() {
            assert!(self.0.set(elements.into()).is_ok(), "a list filled twice");
        }
    }
}

impl<T> std::ops::Deref for Filled<T> {
    type Target = [T];
    fn deref(&self) -> &[T] {
        self.0.get().map_or(&[], |list| list)
    }
}

const _: () = assert!(size_of::<DeclTable>() == 5 * size_of::<usize>());

/// Declarations belonging to an op array (functions, closures, classes,
/// constant attributes).
#[derive(Debug, Default)]
pub struct DeclTable {
    /// User functions (named and closures, by index).
    pub functions: Filled<crate::func::Fun>,
    /// Class declarations.
    pub classes: Filled<Rc<crate::class::ClassDecl>>,
    /// Attributes of `const` statements (PHP 8.5): one list a statement
    /// with attributes, in the file's order.
    pub const_attributes: Filled<Rc<Vec<crate::class::AttributeInfo>>>,
    /// The closures' source offsets: each closure's start byte and its
    /// index in `functions` (a file's table).
    pub closure_starts: Filled<(u32, u32)>,
    /// The anonymous classes' source offsets: each one's start byte and its
    /// index in `classes`.
    pub anon_class_starts: Filled<(u32, u32)>,
}

impl Drop for DeclTable {
    /// A kept link of a class declared here may be of no script any more.
    fn drop(&mut self) {
        if !self.classes.is_empty() {
            crate::classlink::note_decls_gone();
        }
    }
}

impl DeclTable {
    /// The attributes of the `const` statement whose first attribute is
    /// number `offset` among the attributes of the file's constants, counted
    /// in the file's order: the `extended_value` of its
    /// `ZEND_DECLARE_ATTRIBUTED_CONST`. (C keeps the attributes of every
    /// constant of a file in the main `op_array`'s table and tells the
    /// statements apart by that number, `zend_attribute.offset`; here each
    /// statement has its own list.)
    #[must_use]
    pub fn const_attributes_at(&self, offset: u32) -> Option<Rc<Vec<crate::class::AttributeInfo>>> {
        let mut first = 0usize;
        for list in self.const_attributes.iter() {
            if first == offset as usize {
                return Some(Rc::clone(list));
            }
            first += list.len();
        }
        None
    }
}
