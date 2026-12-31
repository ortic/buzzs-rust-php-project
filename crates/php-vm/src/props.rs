// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Object properties (`zend_std_read_property`, `zend_std_write_property`,
//! `zend_std_has_property`, `zend_std_unset_property`, magic `__get` & co.)
//! and object instantiation.

use crate::class::{cflags, Class, ConstExpr, InternalKind, PropInfo, StaticProp};
use crate::exec::scope_display;
use crate::ext::PropCtx;
use crate::func::flags;
use crate::object::{self, oflags, ObjectData};
use crate::opcode::FetchMode;
use crate::place::{PropContainer, StaticWrite};
use crate::reflection::lazy::LazyOp;
use crate::typecheck::{given_type, TypeCtx};
use crate::vm::{Vm, VmResult};
use php_runtime::{ArrayKey, BinaryOp, HashTable, Obj, PhpRef, Value, ZArray, ZStr};
use php_runtime::{KeyOwned, KeyRef, Kind, Owned};
use std::rc::Rc;

/// Class flags that make `new` fail (`object_init_ex` checks them in one
/// test before reporting which one applies).
pub(crate) const NOT_INSTANTIABLE: u32 =
    cflags::INTERFACE | cflags::TRAIT | cflags::ENUM | cflags::ABSTRACT | cflags::NO_NEW;

/// Result of a property lookup.
pub(crate) enum PropLookup {
    /// A declared, accessible property.
    Found(Rc<PropInfo>),
    /// A declared property the scope cannot access.
    Inaccessible(Rc<PropInfo>),
    /// No declared property: dynamic.
    NotFound,
}

/// Borrowed result of a property lookup (no `Rc<PropInfo>` clone/drop).
pub(crate) enum PropLookupRef<'a> {
    /// A declared, accessible property.
    Found(&'a Rc<PropInfo>),
    /// A declared property the scope cannot access.
    Inaccessible(&'a Rc<PropInfo>),
    /// No declared property: dynamic.
    NotFound,
}

pub(crate) const G_GET: u8 = 0;
pub(crate) const G_SET: u8 = 1;
pub(crate) const G_ISSET: u8 = 2;
pub(crate) const G_UNSET: u8 = 3;
/// Not a recursion guard: marks a readonly property of an object being
/// cloned that was already re-initialized (`IS_PROP_REINITABLE` cleared).
const G_REINIT: u8 = 4;

/// Whether a property's declaring class name and a class's name are the
/// same class: one string (both cloned from the declaration, the common
/// case: a private property read in its own class), else compared as
/// class names are, without case.
#[inline]
pub(crate) fn same_class_name(a: &ZStr, b: &ZStr) -> bool {
    // (Declared names are interned: mostly one string.)
    ZStr::ptr_eq(a, b) || same_class_name_bytes(a, b)
}

/// [`same_class_name`] of two strings.
fn same_class_name_bytes(a: &ZStr, b: &ZStr) -> bool {
    // Mostly the very spelling (two copies of the declared name): the
    // word-wise `zend_string_equals` before the byte-wise case fold.
    // Names of different classes mostly share a namespace prefix and
    // differ at the end, so the last byte is compared before the rest.
    a == b
        || (a.len() == b.len()
            && a.as_bytes()
                .last()
                .zip(b.as_bytes().last())
                .is_none_or(|(x, y)| x.eq_ignore_ascii_case(y))
            && a.eq_ignore_ascii_case(b.as_bytes()))
}

/// Whether the evaluated `defaults` of `cls` are the declaration's own
/// literals, as every request that is handed the class again would find
/// them: nothing was computed for them, and nothing else is evaluated with
/// them (a static property's or a constant's expression). A static
/// property with a literal default, or none, is no obstacle (`Macroable`'s
/// `$macros = []` sits in most classes of a Laravel application): a
/// request that finds the defaults in place gives it its value at its
/// first use ([`Vm::static_prop_cell`]), as in a class that is never
/// instantiated.
fn defaults_last(cls: &Class, defaults: &[Value]) -> bool {
    let same = |v: &Value, lit: &Value| match (v.as_str(), v.as_array()) {
        (Some(s), _) => lit.as_str().is_some_and(|l| ZStr::ptr_eq(s, l)),
        (_, Some(a)) => lit.as_array().is_some_and(|l| ZArray::ptr_eq(a, l)),
        _ => false,
    };
    // (`HAS_CODE_DEFAULTS` is of its constants and static properties too,
    // and of its parents'.)
    cls.flags & (cflags::INTERNAL | cflags::HAS_CODE_DEFAULTS) == 0
        && cls.props.len() == defaults.len()
        && cls
            .props
            .iter()
            .zip(defaults)
            .all(|(p, v)| match &p.default {
                None => true,
                // (A refcounted value is the literal itself, held by the
                // declaration, not a copy made in this request.)
                Some(ConstExpr::Value(lit)) => !v.is_refcounted() || same(v, lit),
                Some(ConstExpr::Code(_) | ConstExpr::Native(_)) => false,
            })
}

/// What [`Vm::undeclared_prop_check`] finds for a name.
pub(crate) enum Undeclared {
    /// A dynamic property (`ZEND_DYNAMIC_PROPERTY_OFFSET`).
    Dynamic,
    /// The same, and the error handler threw at the notice: php-src goes on
    /// with the exception pending ([`Vm::go_on_after_throw`]).
    Thrown(crate::vm::Throw),
    /// No access (`ZEND_WRONG_PROPERTY_OFFSET`).
    Wrong,
}

/// What [`Vm::has_plain_property`] says of a property.
pub(crate) enum Has {
    /// The answer of `isset()`, or of `empty()`.
    Answer(bool),
    /// `__isset()` is to be asked ([`Vm::has_by_magic`]).
    Magic,
    /// The general path's: a hook, a conversion that may run code, or a
    /// static property of the name.
    Unknown,
}

impl Has {
    /// The answer for a property that isn't there.
    fn missing(cls: &Class, empty: bool) -> Has {
        if cls.magic.isset.is_none() {
            Has::Answer(empty)
        } else {
            Has::Magic
        }
    }
}

impl Vm {
    /// Whether an object is an instance of the (lower-case) class name.
    pub(crate) fn instance_of(&self, o: &Obj, lc: &[u8]) -> bool {
        object::class_of(o).instance_of_name(lc)
    }

    fn class_by_name(&self, name: &ZStr) -> Option<Rc<Class>> {
        // (Lower-cased on the stack: a protected property's access check
        // looks its declaring class up on every miss of the cache.)
        if let Some(c) = self.classes.known(name) {
            return Some(c.clone());
        }
        let c = crate::classlink::with_lc(name.as_bytes(), |lc| self.classes.get(lc).cloned())?;
        self.classes.remember(name, &c);
        Some(c)
    }

    /// Borrowed property visibility lookup (`zend_get_property_info` order):
    /// skips the ancestor-scope probe entirely when `cls` has no ancestor
    /// private properties (`HAS_ANCESTOR_PRIVATE` clear) and never clones
    /// `Rc<PropInfo>`.
    pub(crate) fn lookup_prop_ref<'a>(
        &self,
        cls: &'a Class,
        name: &ZStr,
        scope: Option<&'a Class>,
    ) -> PropLookupRef<'a> {
        if cls.flags & cflags::HAS_ANCESTOR_PRIVATE != 0 {
            if let Some(s) = scope {
                if !std::ptr::eq(s, cls) {
                    if let Some(pi) = s.prop_map.get(name) {
                        if pi.visibility() == flags::PRIVATE
                            && pi.flags & flags::STATIC == 0
                            && same_class_name(&pi.class, &s.name)
                            && cls.is_subclass_of(s)
                        {
                            return PropLookupRef::Found(pi);
                        }
                    }
                }
            }
        }
        let Some(pi) = cls.prop_map.get(name) else {
            return PropLookupRef::NotFound;
        };
        if pi.flags & flags::STATIC != 0 {
            return PropLookupRef::NotFound;
        }
        match pi.visibility() {
            flags::PUBLIC => PropLookupRef::Found(pi),
            // From the object's own class: its declaration's root is an
            // ancestor of the class or the class itself.
            flags::PROTECTED if scope.is_some_and(|s| std::ptr::eq(s, cls)) => {
                PropLookupRef::Found(pi)
            }
            flags::PRIVATE => {
                if scope.is_some_and(|s| same_class_name(&pi.class, &s.name)) {
                    PropLookupRef::Found(pi)
                } else {
                    PropLookupRef::Inaccessible(pi)
                }
            }
            _ => {
                // `is_protected_compatible_scope(prototype->ce, scope)`.
                let ok = scope.is_some_and(|s| {
                    let by_name;
                    let root = if let Some(r) = prop_proto_in(cls, pi) {
                        Some(r)
                    } else {
                        by_name = self.prop_proto_class(pi);
                        by_name.as_deref()
                    };
                    root.is_none_or(|root| s.is_subclass_of(root) || root.is_subclass_of(s))
                });
                if ok {
                    PropLookupRef::Found(pi)
                } else {
                    PropLookupRef::Inaccessible(pi)
                }
            }
        }
    }

    /// Property visibility lookup.
    pub(crate) fn lookup_prop(
        &self,
        cls: &Rc<Class>,
        name: &ZStr,
        scope: Option<&Rc<Class>>,
    ) -> PropLookup {
        match self.lookup_prop_ref(cls, name, scope.map(Rc::as_ref)) {
            PropLookupRef::Found(pi) => PropLookup::Found(pi.clone()),
            PropLookupRef::Inaccessible(pi) => PropLookup::Inaccessible(pi.clone()),
            PropLookupRef::NotFound => PropLookup::NotFound,
        }
    }

    /// `prop_info->prototype->ce`: the class of the topmost non-private
    /// declaration of an instance property.
    fn prop_proto_class(&self, pi: &PropInfo) -> Option<Rc<Class>> {
        let mut root = self.class_by_name(&pi.class)?;
        while let Some(p) = root.parent.clone() {
            if p.prop_map
                .get(&pi.name)
                .is_some_and(|x| x.visibility() != flags::PRIVATE && x.flags & flags::STATIC == 0)
            {
                root = p;
            } else {
                break;
            }
        }
        Some(root)
    }

    fn guard_active(&self, o: &Obj, name: &ZStr, kind: u8) -> bool {
        // (Whose ever it is: without one of the name there is nothing to
        // look for in the frames.)
        if !self.prop_guards.any_of(name, kind) {
            return false;
        }
        self.prop_guards.contains(o.handle(), name, kind)
            || object::data(o).extra().is_some_and(|e| {
                e.lazy.borrow().as_ref().is_some_and(|info| {
                    info.proxy
                        && info.initialized
                        && info.instance.as_ref().is_some_and(|instance| {
                            self.prop_guards.contains(instance.handle(), name, kind)
                        })
                })
            })
            // A proxy's guard covers its instance: the frames' `$this` are
            // tested for being the proxy first, which nearly none is, and
            // only then looked up in the set.
            || self
                .frames
                .iter()
                .filter_map(|f| f.this().cloned())
                .chain(crate::zend_execute::zend_frames_this(self))
                .any(|this| {
                    object::data(&this).extra().is_some_and(|e| {
                        e.lazy
                            .try_borrow()
                            .ok()
                            .as_deref()
                            .and_then(Option::as_ref)
                            .is_some_and(|info| {
                                info.proxy
                                    && info.initialized
                                    && info
                                        .instance
                                        .as_ref()
                                        .is_some_and(|instance| Obj::ptr_eq(instance, o))
                            })
                    }) && self.prop_guards.contains(this.handle(), name, kind)
                })
    }

    pub(crate) fn with_guard<T>(
        &mut self,
        o: &Obj,
        name: &ZStr,
        kind: u8,
        f: impl FnOnce(&mut Vm) -> VmResult<T>,
    ) -> VmResult<T> {
        let handle = o.handle();
        self.prop_guards.insert(handle, name.clone(), kind);
        let r = f(self);
        self.prop_guards.remove(handle, name, kind);
        r
    }

    pub(crate) fn call_magic_get(&mut self, o: &Obj, name: &ZStr) -> VmResult<Value> {
        let m = object::class_of(o).magic.get.clone().expect("__get");
        self.with_guard(o, name, G_GET, |vm| {
            vm.call_known_method(o, &m, &mut [Value::Str(name.clone())])
        })
    }

    /// [`Vm::call_magic_get`] of an object the caller holds a handle of
    /// for the call, and releases after it (`GC_ADDREF(zobj)` and
    /// `OBJ_RELEASE(zobj)` in `zend_std_read_property`).
    pub(crate) fn call_magic_get_held(&mut self, o: &Obj, name: &ZStr) -> VmResult<Value> {
        let plain = match &object::class_of(o).magic.get {
            Some(m) if !self.has_observers() => self.plain_method(m),
            _ => None,
        };
        let Some(oa) = plain else {
            return self.call_magic_get(o, name);
        };
        self.with_guard(o, name, G_GET, |vm| {
            let word = crate::zend_execute::obj_word(o);
            // SAFETY: a method of the object's class, which the object
            // keeps, as the caller's handle keeps the object; it takes
            // nothing by reference ([`Vm::plain_method`]).
            unsafe {
                crate::zend_execute::call_plain_fast(
                    vm,
                    &*oa,
                    word,
                    true,
                    &mut [Value::Str(name.clone())],
                )
            }
        })
    }

    pub(crate) fn has_magic(&self, o: &Obj, name: &ZStr, kind: u8) -> bool {
        let c = object::class_of(o);
        let m = match kind {
            G_GET => c.magic.get.is_some(),
            G_SET => c.magic.set.is_some(),
            G_ISSET => c.magic.isset.is_some(),
            _ => c.magic.unset.is_some(),
        };
        m && !self.guard_active(o, name, kind)
    }

    #[cold]
    fn inaccessible_error(
        &mut self,
        cls: &Rc<Class>,
        pi: &PropInfo,
        verb: &str,
    ) -> crate::vm::Throw {
        let vis = if pi.visibility() == flags::PRIVATE {
            "private"
        } else {
            "protected"
        };
        let _ = cls;
        self.make_throw(
            "Error",
            &format!(
                "Cannot {verb} {vis} property {}::${}",
                object::display_name(&cls.name),
                pi.name
            ),
        )
    }

    #[cold]
    pub(crate) fn undefined_property_warning(&mut self, o: &Obj, name: &ZStr) -> VmResult<()> {
        self.warning(&format!(
            "Undefined property: {}::${}",
            crate::errors::diag(object::display_name(&object::class_of(o).name).as_bytes()),
            crate::errors::diag(name.as_bytes())
        ))
    }

    /// Whether the current code is a hook of property `pi` on `o`.
    fn in_hook(&self, pi: &PropInfo, o: &Obj) -> bool {
        if self.zend_on_top() {
            // The innermost user frame on C's ops
            // (`EX(func)->common.prop_info`): a hook of this property,
            // its `$this` the object (`zend_should_call_hook`: or the
            // real instance of an initialized lazy proxy).
            // SAFETY: the chain of live frames on C's ops.
            return unsafe { crate::zend_execute::frame_hook(self.current_execute_data) }
                .is_some_and(|(n, this)| {
                    *n == pi.name
                        && this.is_some_and(|t| {
                            Obj::ptr_eq(t, o)
                                || object::data(t).extra().is_some_and(|e| {
                                    e.lazy.borrow().as_ref().is_some_and(|i| {
                                        i.proxy
                                            && i.initialized
                                            && i.instance
                                                .as_ref()
                                                .is_some_and(|x| Obj::ptr_eq(x, o))
                                    })
                                })
                        })
                });
        }
        let Some(f) = self
            .frames
            .iter()
            .rev()
            .find(|f| f.kind() != crate::vm::FrameKind::Builtin)
        else {
            return false;
        };
        let Some(uf) = f.ufunc() else { return false };
        match &uf.hook_prop {
            // `zend_should_call_hook`: the hook's `$this`, or the real
            // instance of an initialized lazy proxy.
            Some(n) => {
                *n == pi.name
                    && f.this().is_some_and(|t| {
                        Obj::ptr_eq(t, o)
                            || object::data(t).extra().is_some_and(|e| {
                                e.lazy.borrow().as_ref().is_some_and(|i| {
                                    i.proxy
                                        && i.initialized
                                        && i.instance.as_ref().is_some_and(|x| Obj::ptr_eq(x, o))
                                })
                            })
                    })
            }
            None => false,
        }
    }

    /// The object holding the backing value of hooked property `pi`
    /// (`lazy_object_for` leaves hooked properties alone): a lazy slot
    /// initializes the object first, an initialized proxy forwards to its
    /// real instance.
    fn lazy_backing(&mut self, o: &Obj, pi: &PropInfo) -> VmResult<Obj> {
        let lazy = object::data(o).extra().is_some_and(|e| {
            e.lazy.borrow().as_ref().is_some_and(|i| {
                if i.initialized {
                    i.proxy
                } else {
                    !i.initializing && i.lazy_slots.get(pi.slot as usize).copied().unwrap_or(false)
                }
            })
        });
        if lazy {
            self.lazy_object_for(o)
        } else {
            Ok(o.clone())
        }
    }

    pub(crate) fn call_hook(
        &mut self,
        o: &Obj,
        f: &crate::func::Fun,
        pi: &PropInfo,
        args: Vec<Value>,
    ) -> VmResult<Value> {
        // Hooks imported from a trait run in the scope of the using class.
        let decl = self
            .class_by_name(f.class_name.as_ref().unwrap_or(&pi.class))
            .filter(|c| !c.is_trait())
            .or_else(|| self.class_by_name(&pi.class))
            .unwrap_or_else(|| object::class_of(o).clone());
        // (A trait's own record of the property: the using class is the
        // topmost of the object's classes that holds it.)
        let decl = if decl.is_trait() {
            let mut c = object::class_of(o).clone();
            while let Some(p) = c.parent.clone() {
                if p.prop_map
                    .get(&pi.name)
                    .is_some_and(|x| std::ptr::eq(&raw const **x, pi))
                {
                    c = p;
                } else {
                    break;
                }
            }
            c
        } else {
            decl
        };
        // `zend_call_known_instance_method()` from the frame writing the
        // property: the hook's parameter is checked in that frame's mode
        // (`ZEND_ARG_USES_STRICT_TYPES()`, a builtin's never strict).
        let strict = self.property_uses_strict_types();
        let mut call = crate::vm::PendingCall {
            this: Some(o.clone()),
            scope: Some(decl),
            called: Some(object::class_of(o).clone()),
            strict,
            ..crate::vm::PendingCall::new(crate::func::Func::User(f.clone()))
        };
        call.args = args.into_iter().collect();
        self.call_pending(call)
    }

    #[cold]
    fn virtual_error(&mut self, o: &Obj, pi: &PropInfo, msg: &str) -> crate::vm::Throw {
        self.make_throw(
            "Error",
            &format!(
                "{msg} {}::${}",
                object::display_name(&object::class_of(o).name),
                pi.name
            ),
        )
    }

    /// Calls a native `read_property` hook with fetch context `ctx`.
    pub(crate) fn native_read_property(
        &mut self,
        o: &Obj,
        name: &ZStr,
        ctx: crate::ext::PropCtx,
    ) -> VmResult<Option<Value>> {
        let Some(f) = object::class_of(o)
            .hooks
            .as_ref()
            .and_then(|h| h.read_property)
        else {
            return Ok(None);
        };
        let saved = std::mem::replace(&mut self.prop_ctx, ctx);
        let r = f(self, o, name);
        self.prop_ctx = saved;
        r
    }

    /// Whether `name` is one the class's native property handlers answer
    /// for themselves ([`crate::ext::ClassHooks::native_props`]): it has no
    /// place a reference could point at (`get_property_ptr_ptr` returning
    /// NULL, `date_interval_get_property_ptr_ptr`).
    pub(crate) fn native_prop_listed(o: &Obj, name: &ZStr) -> bool {
        object::class_of(o)
            .hooks
            .as_ref()
            .and_then(|h| h.native_props)
            .is_some_and(|names| names.contains(&name.as_bytes()))
    }

    /// Whether the class's native handlers answer for the names an object
    /// has no property of ([`crate::ext::ClassHooks::standard_props`]): what
    /// they give for such a name is all there is of it.
    pub(crate) fn native_props_by_object(o: &Obj) -> bool {
        object::class_of(o)
            .hooks
            .as_ref()
            .is_some_and(|h| h.standard_props.is_some())
    }

    /// Whether a value the native `read_property` hook returned for `name`
    /// stands in for `get_property_ptr_ptr` returning NULL: the property is
    /// declared virtual (no storage), or readonly / `private(set)`, where
    /// the standard storage could not be modified indirectly anyway (DOM's
    /// `previousSibling`, `classList`).
    #[cold]
    #[inline(never)]
    pub(crate) fn native_prop_without_ptr(o: &Obj, name: &ZStr) -> bool {
        object::class_of(o).prop_map.get(name).is_some_and(|pi| {
            pi.is_virtual() || pi.flags & (flags::READONLY | flags::SET_MASK) != 0
        })
    }

    /// Initialized plain public slots need no lazy, native or visibility
    /// dispatch. Declared public properties are never shadowed by an object's
    /// dynamic property table, and subclasses without ancestor private
    /// properties (`HAS_ANCESTOR_PRIVATE` clear) cannot have a public property
    /// shadowed by a parent-private scope lookup.
    pub(crate) fn plain_property_slot(
        data: &ObjectData,
        name: &ZStr,
        write: bool,
        _dyn_exists: Option<bool>,
    ) -> Option<usize> {
        let slot = Self::public_property_slot(data, name, write)?;
        match data.slots.borrow().get(slot).map(Value::kind) {
            Some(Kind::Undef) => (write && data.class.magic.set.is_none()).then_some(slot),
            Some(Kind::Reference(_)) | None => None,
            Some(_) => Some(slot),
        }
    }

    /// The slot of a property [`Self::plain_property_slot`] answers for,
    /// whatever is in it.
    #[inline(always)]
    #[allow(clippy::inline_always)] // the lookup of each access by name
    pub(crate) fn public_property_slot(
        data: &ObjectData,
        name: &ZStr,
        write: bool,
    ) -> Option<usize> {
        let cls = &data.class;
        // (Magic methods do not matter here: `__get`, `__set`, `__isset`
        // and `__unset` run only for a property that is inaccessible or
        // unset, and an unset slot is answered by the callers: a read
        // declines, a write takes it only without `__set`.)
        if cls.prop_map.is_empty()
            || cls.flags & cflags::HAS_ANCESTOR_PRIVATE != 0
            || !cls.std_props()
            || !data.not_lazy()
        {
            return None;
        }
        let pi = cls.prop_map.get(name)?;
        if pi.flags != flags::PUBLIC || pi.hooks.is_some() || (write && pi.ty.is_some()) {
            return None;
        }
        Some(pi.slot as usize)
    }

    /// `zend_std_has_property` of an object without handlers of its own (one
    /// lookup in the class, then one in the object's table): the answer of
    /// `isset()`, or of `empty()`.
    pub(crate) fn has_plain_property(&self, data: &ObjectData, name: &ZStr, empty: bool) -> Has {
        fn answer(v: &Value, empty: bool) -> Has {
            Has::Answer(match v.kind() {
                Kind::Undef => return Has::Unknown,
                // (Read where it is: a handle would make a possible root.)
                Kind::Reference(r) => {
                    return r.try_borrow().map_or(Has::Unknown, |v| answer(&v, empty));
                }
                Kind::Null => empty,
                _ if !empty => true,
                Kind::Bool(b) => !*b,
                Kind::Int(i) => *i == 0,
                Kind::Float(f) if !f.is_nan() => *f == 0.0,
                Kind::Str(s) => s.is_empty() || s.as_bytes() == b"0",
                Kind::Array(a) => a.is_empty(),
                _ => return Has::Unknown,
            })
        }
        let cls = &data.class;
        if cls.flags & cflags::HAS_ANCESTOR_PRIVATE != 0 || !cls.std_props() || !data.not_lazy() {
            return Has::Unknown;
        }
        if let Some(pi) = cls.prop_map.get(name) {
            if (pi.flags != flags::PUBLIC && !self.sees_property(cls, name)) || pi.hooks.is_some() {
                return if pi.hooks.is_some() || pi.flags & flags::STATIC != 0 {
                    Has::Unknown
                } else {
                    Has::missing(cls, empty)
                };
            }
            let slot = pi.slot as usize;
            let slots = data.slots.borrow();
            return match slots.get(slot) {
                // (A property not initialized yet skips `__isset()`.)
                Some(v) if v.is_undef() && !data.slot_uninit(slot, pi.ty.is_some()) => {
                    Has::missing(cls, empty)
                }
                Some(v) if v.is_undef() => Has::Answer(empty),
                Some(v) => answer(v, empty),
                None => Has::Unknown,
            };
        }
        let table = data.dynamic.borrow();
        match table.as_ref().and_then(|t| t.get_str(name)) {
            // (A static property of the name may hide it.)
            Some(_) if cls.has_static(name) => Has::Unknown,
            Some(v) => answer(v, empty),
            None => Has::missing(cls, empty),
        }
    }

    /// Whether the running code sees the declared property that isn't
    /// public.
    #[inline(never)]
    fn sees_property(&self, cls: &Class, name: &ZStr) -> bool {
        // SAFETY: the scope is the class of a running function, alive for
        // this lookup.
        let scope = self.scope_ptr().map(|p| unsafe { &*p });
        matches!(
            self.lookup_prop_ref(cls, name, scope),
            PropLookupRef::Found(_)
        )
    }

    /// `isset()` or `empty()` of a property [`Has::Magic`] was said of. Both
    /// are held here: `__isset()` may let go of the variables they are in.
    #[inline(never)]
    pub(crate) fn has_by_magic(&mut self, o: &Obj, name: &ZStr, empty: bool) -> VmResult<bool> {
        if !self.has_magic(o, name, G_ISSET) {
            return Ok(empty);
        }
        let (o, name) = (o.clone(), name.clone());
        self.magic_isset(&o, &name, empty)
    }

    /// `$o->name .= $rhs` (a string or an int) on an existing dynamic
    /// property holding a string: `zend_std_get_property_ptr_ptr` returns
    /// its slot in `zobj->properties` (the table separated while shared),
    /// magic or not, and `concat_function` extends the string there.
    /// `None`, for the general path, when the class has native property
    /// handlers, declares the name or has ancestor private properties (the
    /// name may then resolve to a declared slot), the object is lazy, the
    /// name starts with a NUL byte (`zend_bad_property_name`), or the
    /// property is missing or does not hold a string directly. `want`
    /// asks for the result value.
    pub(crate) fn dynamic_prop_concat(
        data: &ObjectData,
        name: &ZStr,
        rhs: &Value,
        want: bool,
    ) -> Option<Value> {
        Self::dynamic_prop_slot(data, name, php_runtime::tymask::STRING, |slot| {
            let php_runtime::KindMut::Str(mut s) = slot.kind_mut() else {
                return None;
            };
            match rhs.kind() {
                Kind::Str(add) => s.append_str(add),
                Kind::Int(i) => s.append_long(*i),
                _ => return None,
            }
            Some(if want {
                Value::Str(s.clone())
            } else {
                Value::Null
            })
        })
    }

    /// `write` on the slot of the existing dynamic property `name` holding a
    /// value of one of the `types`; `None` where [`Self::dynamic_prop_concat`]
    /// leaves the property to the general path.
    #[inline]
    pub(crate) fn dynamic_prop_slot(
        data: &ObjectData,
        name: &ZStr,
        types: u16,
        write: impl FnOnce(&mut php_runtime::Slot) -> Option<Value>,
    ) -> Option<Value> {
        let cls = &data.class;
        if !cls.std_props()
            || cls.flags & cflags::HAS_ANCESTOR_PRIVATE != 0
            || !data.not_lazy()
            || name.as_bytes().first() == Some(&0)
            || cls.prop_map.contains_key(name)
            || cls.has_static(name)
        {
            return None;
        }
        let mut dynp = data.dynamic.try_borrow_mut().ok()?;
        let t = dynp.as_mut()?;
        if !t.get_str(name)?.ty_in(types) {
            return None;
        }
        write(t.make_mut().get_str_mut(name)?)
    }

    /// Reads `$o->name`.
    #[allow(clippy::too_many_lines)]
    pub(crate) fn read_property(
        &mut self,
        o: &Obj,
        name: &ZStr,
        mode: FetchMode,
    ) -> VmResult<Value> {
        let mut data = object::data(o);
        if let Some(slot) = Self::plain_property_slot(data, name, false, None) {
            return Ok(data.slots.borrow()[slot].clone());
        }
        if self.reads_through_magic(o, data, name, mode) {
            return self.magic_read(o, name, mode);
        }
        // The lazy-object init runs only for objects that can be lazy:
        // with the LAZY flag clear the state is stably `None` (every
        // writer brackets its change with the flag), so
        // `lazy_object_for` would only clone the handle and return it —
        // skipping the call is equivalent minus the clone pair.
        let lazy_target;
        let o: &Obj = if data.not_lazy() {
            o
        } else {
            lazy_target =
                self.lazy_object_for_prop(o, name, LazyOp::Read(mode == FetchMode::Is))?;
            data = object::data(&lazy_target);
            &lazy_target
        };
        // Borrowed, not cloned: nothing below moves `cls`.
        let cls = &data.class;
        let ctx = if mode == FetchMode::Is {
            crate::ext::PropCtx::Isset
        } else {
            crate::ext::PropCtx::Read
        };
        // C's `FETCH_OBJ_R` calls `zobj->handlers->read_property` through
        // the class's handler table, but for a plain class that handler is
        // `zend_std_read_property` itself — the same lookup that follows
        // here — so the only classes whose call can produce a value are
        // the ones with a native `read_property` hook. `native_read_property`
        // tests exactly that (`hooks.read_property` is None whenever
        // `cls.hooks` is None), so gate the call on the same test: a plain
        // class skips it entirely. For a class with such a hook this is
        // the read path of every name the hook may answer
        // (`prop_cache_fill_at` caches a declared slot only for a name the
        // class lists as not the hook's, `ClassHooks::native_props`).
        if cls.hooks.is_some() {
            if let Some(v) = self.native_read_property(o, name, ctx)? {
                return Ok(v);
            }
        }
        // Compute scope pointer without `Rc` refcount traffic, only when a
        // declared/static/ancestor-private lookup could actually consult it.
        let scope_ptr = if cls.flags & cflags::HAS_ANCESTOR_PRIVATE == 0
            && cls.prop_map.is_empty()
            && cls.static_map.is_empty()
        {
            None
        } else {
            self.scope_ptr()
        };
        // SAFETY: `scope_ptr` points to a `Class` kept alive by the VM's class
        // table / call stack for the duration of this non-mutating lookup.
        let scope_ref = scope_ptr.map(|p| unsafe { &*p });
        let found = if cls.prop_map.is_empty()
            && (cls.flags & cflags::HAS_ANCESTOR_PRIVATE == 0
                || scope_ref
                    .is_none_or(|s| std::ptr::eq(s, Rc::as_ptr(cls)) || s.prop_map.is_empty()))
        {
            PropLookup::NotFound
        } else {
            match self.lookup_prop_ref(cls, name, scope_ref) {
                PropLookupRef::Found(pi) => {
                    // Fast inline return for initialized non-hooked declared slots
                    // without cloning `Rc<PropInfo>`.
                    if pi.hooks.is_none() {
                        let v = data.slots.borrow()[pi.slot as usize].clone();
                        if let Some(v) = v.into_opt() {
                            return Ok(v.deref());
                        }
                    }
                    PropLookup::Found(pi.clone())
                }
                PropLookupRef::Inaccessible(pi) => PropLookup::Inaccessible(pi.clone()),
                PropLookupRef::NotFound => PropLookup::NotFound,
            }
        };
        match found {
            PropLookup::Found(pi) => {
                if let Some(h) = pi.hooks.clone() {
                    if !self.in_hook(&pi, o) {
                        if let Some(g) = &h.get {
                            return Ok(self.call_hook(o, g, &pi, Vec::new())?.deref());
                        }
                        if pi.is_virtual() {
                            std::hint::cold_path();
                            return Err(self.virtual_error(
                                o,
                                &pi,
                                "Cannot read from set-only virtual property",
                            ));
                        }
                    } else if pi.is_virtual() {
                        std::hint::cold_path();
                        return Err(self.virtual_error(
                            o,
                            &pi,
                            "Must not read from virtual property",
                        ));
                    }
                }
                let backing;
                let o = if pi.hooks.is_some() {
                    backing = self.lazy_backing(o, &pi)?;
                    data = object::data(&backing);
                    &backing
                } else {
                    o
                };
                let v = data.slots.borrow()[pi.slot as usize].clone();
                if let Some(v) = v.into_opt() {
                    return Ok(v.deref());
                }
                let uninit = data.slot_uninit(pi.slot as usize, pi.ty.is_some());
                if !uninit && self.has_read_magic(o, name, mode) {
                    // (Nothing to verify where `__isset()` said no.)
                    let Some(mut v) = self.magic_read_asked(o, name, mode)? else {
                        return Ok(Value::Null);
                    };
                    self.verify_magic_get_result(&pi, &mut v)?;
                    return Ok(v);
                }
                if pi.ty.is_some() {
                    if mode == FetchMode::Is {
                        return Ok(Value::Null);
                    }
                    return Err(self.make_throw(
                        "Error",
                        &format!(
                            "Typed property {}::${} must not be accessed before initialization",
                            pi.class, pi.name
                        ),
                    ));
                }
                if mode == FetchMode::Read {
                    self.undefined_property_warning(o, name)?;
                }
                Ok(Value::Null)
            }
            PropLookup::Inaccessible(pi) => {
                if self.has_read_magic(o, name, mode) {
                    return self.magic_read(o, name, mode);
                }
                if mode == FetchMode::Is {
                    return Ok(Value::Null);
                }
                Err(self.inaccessible_error(cls, &pi, "access"))
            }
            PropLookup::NotFound => {
                let silent = mode == FetchMode::Is || cls.magic.get.is_some();
                match self.undeclared_prop_check(cls, name, silent, scope_ref)? {
                    Undeclared::Dynamic => {}
                    // (What is read is lost.)
                    Undeclared::Thrown(t) => return Err(t),
                    Undeclared::Wrong => {
                        if self.has_read_magic(o, name, mode) {
                            return self.magic_read(o, name, mode);
                        }
                        if mode == FetchMode::Is {
                            return Ok(Value::Null);
                        }
                        self.undeclared_prop_check(cls, name, false, scope_ref)?;
                        return Ok(Value::Null);
                    }
                }
                let v = data
                    .dynamic
                    .borrow()
                    .as_ref()
                    .and_then(|t| t.get_str(name).cloned());
                if let Some(v) = v {
                    return Ok(v.deref());
                }
                if self.has_read_magic(o, name, mode) {
                    return self.magic_read(o, name, mode);
                }
                if mode == FetchMode::Read {
                    self.undefined_property_warning(o, name)?;
                }
                Ok(Value::Null)
            }
        }
    }

    /// Whether a read of `$o->name` is one the rest of [`Vm::read_property`]
    /// would hand to [`Vm::magic_read`] without doing anything else first:
    /// a class with `__get` and no native handlers, an object that is not
    /// lazy, a name that is neither mangled nor empty, declared neither as
    /// an instance nor as a static property of the class or the calling
    /// scope (`lookup_prop` finds nothing, `undeclared_prop_check` raises
    /// nothing), absent from the object's dynamic properties, with no guard
    /// on it (`zend_std_read_property` reaching `zend_std_call_getter`).
    /// The usual `__get` case gets there after a few lookups instead of
    /// the property lookup's whole ladder. `data` is the caller's hoisted
    /// [`crate::object::data`] of `o`, resolved once for the whole ladder.
    fn reads_through_magic(
        &self,
        o: &Obj,
        data: &ObjectData,
        name: &ZStr,
        mode: FetchMode,
    ) -> bool {
        let cls = &data.class;
        if cls.magic.get.is_none() || !cls.std_props() || !data.not_lazy() {
            return false;
        }
        let b = name.as_bytes();
        if b.first().is_none_or(|&c| c == 0)
            || cls.prop_map.contains_key(name)
            || cls.find_static(b).is_some()
        {
            return false;
        }
        if let Some(s) = self.scope() {
            if !Rc::ptr_eq(&s, cls) && (s.prop_map.contains_key(name) || s.find_static(b).is_some())
            {
                return false;
            }
        }
        if data
            .dynamic
            .borrow()
            .as_ref()
            .is_some_and(|table| table.get_str(name).is_some())
        {
            return false;
        }
        self.has_read_magic(o, name, mode)
    }

    /// Whether a read may go to `__get()` (or, for `isset`-style fetches,
    /// to `__isset()`).
    pub(crate) fn has_read_magic(&self, o: &Obj, name: &ZStr, mode: FetchMode) -> bool {
        self.has_magic(o, name, G_GET)
            || (mode == FetchMode::Is && self.has_magic(o, name, G_ISSET))
    }

    /// `zend_get_property_offset` for a name without a declared instance
    /// property: a mangled name (`"\0..."`) or a static property of that
    /// name. Accessible statics give the "Accessing static property ... as
    /// non static" notice (unless `silent`) and are then treated as
    /// dynamic; [`Undeclared::Wrong`]: magic methods take over, or the
    /// caller reports it by calling again with `silent` off, which throws.
    pub(crate) fn undeclared_prop_check(
        &mut self,
        cls: &Class,
        name: &ZStr,
        silent: bool,
        scope: Option<&Class>,
    ) -> VmResult<Undeclared> {
        if name.as_bytes().first() == Some(&0) {
            if silent {
                return Ok(Undeclared::Wrong);
            }
            return Err(self.make_throw("Error", "Cannot access property starting with \"\\0\""));
        }
        // C's `zend_get_property_offset` short-circuits when the class has no
        // static properties and no ancestor private properties.
        if cls.static_map.is_empty()
            && (cls.flags & cflags::HAS_ANCESTOR_PRIVATE == 0
                || scope.is_none_or(|s| std::ptr::eq(s, cls) || s.static_map.is_empty()))
        {
            return Ok(Undeclared::Dynamic);
        }
        // `zend_get_parent_private_property`: the scope's own private
        // static wins over what the object's class sees.
        let parent_private = if cls.flags & cflags::HAS_ANCESTOR_PRIVATE != 0 {
            scope.and_then(|s| {
                if std::ptr::eq(s, cls) || !cls.is_subclass_of(s) {
                    return None;
                }
                s.find_static(&name)
                    .filter(|p| {
                        p.flags & flags::PRIVATE != 0
                            && p.class.eq_ignore_ascii_case(s.name.as_bytes())
                    })
                    .map(|p| (p.flags, p.class.clone()))
            })
        } else {
            None
        };
        let Some((sflags, sclass)) =
            parent_private.or_else(|| cls.find_static(&name).map(|p| (p.flags, p.class.clone())))
        else {
            return Ok(Undeclared::Dynamic);
        };
        let in_scope = scope
            .as_ref()
            .is_some_and(|s| s.name.eq_ignore_ascii_case(sclass.as_bytes()));
        let accessible = match sflags & flags::VISIBILITY {
            flags::PRIVATE => {
                if !in_scope && !sclass.eq_ignore_ascii_case(cls.name.as_bytes()) {
                    // A parent's private static: plain dynamic property.
                    return Ok(Undeclared::Dynamic);
                }
                in_scope
            }
            flags::PROTECTED => {
                in_scope
                    || scope.as_ref().is_some_and(|s| {
                        self.class_by_name(&sclass)
                            .is_some_and(|d| s.is_subclass_of(&d) || d.is_subclass_of(s))
                    })
            }
            _ => true,
        };
        if !accessible {
            if silent {
                return Ok(Undeclared::Wrong);
            }
            let vis = if sflags & flags::PRIVATE != 0 {
                "private"
            } else {
                "protected"
            };
            return Err(self.make_throw(
                "Error",
                &format!(
                    "Cannot access {vis} property {}::${}",
                    object::display_name(&cls.name),
                    name
                ),
            ));
        }
        if !silent {
            let told = self.notice(&format!(
                "Accessing static property {}::${} as non static",
                object::display_name(&cls.name),
                name
            ));
            match told {
                Ok(()) => {}
                Err(t @ crate::vm::Throw::Exception(_)) => return Ok(Undeclared::Thrown(t)),
                Err(t) => return Err(t),
            }
        }
        Ok(Undeclared::Dynamic)
    }

    /// `__isset()` may have written the property (GH-12695): its current
    /// value, if it now exists.
    fn materialised_prop(&self, o: &Obj, name: &ZStr) -> Option<Value> {
        let cls = object::class_of(o).clone();
        let scope = self.scope();
        match self.lookup_prop(&cls, name, scope.as_ref()) {
            PropLookup::Found(pi) if !pi.is_virtual() => object::data(o).slots.borrow()
                [pi.slot as usize]
                .as_opt()
                .map(Value::deref),
            PropLookup::NotFound => object::data(o)
                .dynamic
                .borrow()
                .as_ref()
                .and_then(|t| t.get_str(name).map(Value::deref)),
            _ => None,
        }
    }

    /// `zend_std_read_property(zobj, name, BP_VAR_IS, …)` for a native
    /// `has_property` handler that reads before it asks
    /// (`date_interval_has_property`): the property's value — a declared or
    /// a dynamic one's, or what `__isset()` (when the class has it) and
    /// then `__get()` give — or `None` where C returns
    /// `&EG(uninitialized_zval)`: nothing there, `__isset()` said no, or no
    /// `__get()` to ask.
    ///
    /// # Errors
    /// What `__isset()`, `__get()` or a property hook throws.
    ///
    /// # Panics
    /// Never: the class has the `__isset()` its guard was taken for.
    pub fn std_read_property_is(&mut self, o: &Obj, name: &ZStr) -> VmResult<Option<Value>> {
        let data = object::data(o);
        if !data.not_lazy() {
            return Ok(None);
        }
        let cls = data.class.clone();
        let scope = self.scope();
        match self.lookup_prop(&cls, name, scope.as_ref()) {
            PropLookup::Found(pi) => {
                if pi.hooks.is_some() {
                    // A hooked property: the general read's (its `get`).
                    return self.read_property(o, name, FetchMode::Is).map(Some);
                }
                let v = data.slots.borrow()[pi.slot as usize].clone();
                if let Some(v) = v.into_opt() {
                    return Ok(Some(v.deref()));
                }
                // An unset slot is the magic methods'; a typed one that
                // was never initialised is not.
                if pi.ty.is_some() && !data.slot_unset(pi.slot as usize) {
                    return Ok(None);
                }
            }
            PropLookup::Inaccessible(_) => {}
            PropLookup::NotFound => {
                let found = self.undeclared_prop_check(&cls, name, true, scope.as_deref())?;
                if !matches!(found, Undeclared::Wrong) {
                    let v = data
                        .dynamic
                        .borrow()
                        .as_ref()
                        .and_then(|t| t.get_str(name).cloned());
                    if let Some(v) = v {
                        return Ok(Some(v.deref()));
                    }
                }
            }
        }
        // `zend_std_read_property`'s magic for `BP_VAR_IS`: `__isset()`
        // first, `__get()` only when it said yes.
        if self.has_magic(o, name, G_ISSET) {
            let m = cls.magic.isset.clone().expect("__isset");
            let r = self.with_guard(o, name, G_ISSET, |vm| {
                vm.call_known_method(o, &m, &mut [Value::Str(name.clone())])
            })?;
            if !self.to_bool(&r)? {
                return Ok(None);
            }
            if let Some(v) = self.materialised_prop(o, name) {
                return Ok(Some(v));
            }
        }
        if !self.has_magic(o, name, G_GET) {
            return Ok(None);
        }
        Ok(Some(self.call_magic_get(o, name)?.deref()))
    }

    pub(crate) fn magic_read(&mut self, o: &Obj, name: &ZStr, mode: FetchMode) -> VmResult<Value> {
        Ok(self.magic_read_asked(o, name, mode)?.unwrap_or(Value::Null))
    }

    /// [`Vm::magic_read`], `None` when `__get()` wasn't called for the value.
    fn magic_read_asked(
        &mut self,
        o: &Obj,
        name: &ZStr,
        mode: FetchMode,
    ) -> VmResult<Option<Value>> {
        if mode == FetchMode::Is && self.has_magic(o, name, G_ISSET) {
            let m = object::class_of(o).magic.isset.clone().expect("__isset");
            let r = self.with_guard(o, name, G_ISSET, |vm| {
                vm.call_known_method(o, &m, &mut [Value::Str(name.clone())])
            })?;
            if !self.to_bool(&r)? {
                return Ok(None);
            }
            if let Some(v) = self.materialised_prop(o, name) {
                return Ok(Some(v));
            }
            if !object::data(o).not_lazy() && !self.has_magic(o, name, G_GET) {
                return self.lazy_read_past_isset(o, name).map(Some);
            }
        }
        if !self.has_magic(o, name, G_GET) {
            return Ok(None);
        }
        Ok(Some(self.call_magic_get(o, name)?.deref()))
    }

    /// `uninit_error:` of `zend_std_read_property()` for the `??` of a lazy
    /// object whose `__isset()` said yes and that has no `__get()` to ask:
    /// what it is initialized to is read, inside the guard of `__isset()`.
    #[cold]
    fn lazy_read_past_isset(&mut self, o: &Obj, name: &ZStr) -> VmResult<Value> {
        self.with_guard(o, name, G_ISSET, |vm| {
            let (target, went_on) = vm.lazy_object_past(o, name, LazyOp::Read(true))?;
            if !went_on {
                return Ok(Value::Null);
            }
            if !vm.has_magic(&target, name, G_ISSET) {
                return vm.read_property(&target, name, FetchMode::Is);
            }
            vm.with_guard(&target, name, G_ISSET, |vm| {
                vm.read_property(&target, name, FetchMode::Is)
            })
        })
    }

    /// `zend_asymmetric_property_has_set_access`.
    pub(crate) fn has_set_access(&self, pi: &PropInfo) -> bool {
        let scope = self.scope();
        let Some(s) = scope else { return false };
        if s.name.eq_ignore_ascii_case(pi.class.as_bytes()) {
            return true;
        }
        if pi.flags & flags::SET_PROTECTED != 0 {
            if let Some(root) = self.prop_proto_class(pi) {
                return s.is_subclass_of(&root) || root.is_subclass_of(&s);
            }
        }
        false
    }

    #[cold]
    fn asym_error(&mut self, cls_name: &ZStr, pi: &PropInfo, op: &str) -> crate::vm::Throw {
        let vis = if pi.flags & flags::SET_PRIVATE != 0 {
            "private(set)"
        } else if pi.flags & flags::READONLY != 0 {
            "protected(set) readonly"
        } else {
            "protected(set)"
        };
        let _ = cls_name;
        let from = self.asym_error_scope();
        self.make_throw(
            "Error",
            &format!(
                "Cannot {op} {vis} property {}::${} from {from}",
                pi.class, pi.name
            ),
        )
    }

    /// The scope named by `zend_asymmetric_visibility_property_modification_error`
    /// (`zend_get_called_scope`).
    #[cold]
    fn asym_error_scope(&self) -> String {
        if self.zend_on_top() {
            // The innermost user code on C's ops: its called scope.
            let ex = self.current_execute_data;
            // SAFETY: the chain of live frames on C's ops.
            let called = unsafe {
                crate::zend_execute::frame_user_this(ex)
                    .map(|o| crate::object::class_of(&o).clone())
                    .or_else(|| crate::zend_execute::frame_called(self, ex))
                    .or_else(|| crate::zend_execute::frame_scope(self, ex))
            };
            return scope_display(called.as_ref());
        }
        let called = self
            .frames
            .iter()
            .rev()
            .find(|f| f.kind() != crate::vm::FrameKind::Builtin)
            .and_then(|f| f.called().cloned().or_else(|| f.scope().cloned()));
        scope_display(called.as_ref())
    }

    /// The set-visibility check of a static property write fetch
    /// (`ZEND_ASSIGN_STATIC_PROP`'s `zend_assign_to_typed_prop`, the
    /// `*_STATIC_PROP` compound/increment/reference handlers and
    /// `zend_fetch_static_prop_helper`, `Zend/zend_vm_def.h`), for a
    /// property whose flags carry a set visibility. Returns whether the
    /// fetch yields no container: `BP_VAR_UNSET` of an uninitialized
    /// property is silently skipped.
    #[cold]
    #[inline(never)]
    pub(crate) fn check_static_set_access(
        &mut self,
        cls: &Rc<Class>,
        name: &ZStr,
        cell: &Rc<std::cell::RefCell<Value>>,
        sw: StaticWrite,
    ) -> VmResult<bool> {
        let Some(sp) = cls.find_static(&name) else {
            return Ok(false);
        };
        if sp.flags & flags::SET_MASK == 0 || self.static_has_set_access(sp) {
            return Ok(false);
        }
        let op = match sw {
            StaticWrite::Assign => "modify",
            StaticWrite::Indirect => "indirectly modify",
            StaticWrite::Fetch | StaticWrite::FetchUnset => {
                // An object is handed out as is (`copy_deref`).
                if matches!(Value::deref(&cell.borrow()).into_owned(), Owned::Object(_)) {
                    return Ok(false);
                }
                if sw == StaticWrite::FetchUnset && crate::typed_refs::static_cell_uninit(cell) {
                    return Ok(true);
                }
                "indirectly modify"
            }
        };
        let vis = if sp.flags & flags::SET_PRIVATE != 0 {
            "private(set)"
        } else {
            "protected(set)"
        };
        let from = self.asym_error_scope();
        Err(self.make_throw(
            "Error",
            &format!(
                "Cannot {op} {vis} property {}::${} from {from}",
                object::display_name(&sp.class),
                sp.name
            ),
        ))
    }

    /// `zend_asymmetric_property_has_set_access` for a static property:
    /// the declaring class, or for `protected(set)` a related class.
    fn static_has_set_access(&self, sp: &crate::class::StaticProp) -> bool {
        let Some(s) = self.scope() else { return false };
        if s.name.eq_ignore_ascii_case(sp.class.as_bytes()) {
            return true;
        }
        if sp.flags & flags::SET_PROTECTED != 0 {
            if let Some(d) = self.find_class_named(&sp.class) {
                return s.is_subclass_of(&d) || d.is_subclass_of(&s);
            }
        }
        false
    }

    /// Readonly / set-visibility checks for writes (`zend_std_write_property`).
    pub(crate) fn check_write_access(
        &mut self,
        o: &Obj,
        pi: &PropInfo,
        initialized: bool,
        op: &str,
    ) -> VmResult<()> {
        if pi.flags & (flags::READONLY | flags::SET_MASK) == 0 {
            return Ok(());
        }
        if pi.flags & flags::READONLY != 0 && initialized && self.readonly_locked(o, pi) {
            let msg = if op == "unset" {
                format!("Cannot unset readonly property {}::${}", pi.class, pi.name)
            } else {
                format!(
                    "Cannot modify readonly property {}::${}",
                    pi.class.to_string_lossy(),
                    pi.name
                )
            };
            return Err(self.make_throw("Error", &msg));
        }
        if pi.flags & flags::SET_MASK != 0 && !self.has_set_access(pi) {
            let cn = object::class_of(o).name.clone();
            return Err(self.asym_error(&cn, pi, op));
        }
        Ok(())
    }

    /// Whether an initialized readonly property may not be modified: only
    /// while cloning (`__clone()`, clone-with) is each one reinitializable,
    /// once (`IS_PROP_REINITABLE`).
    pub(crate) fn readonly_locked(&self, o: &Obj, pi: &PropInfo) -> bool {
        object::data(o).flags.get() & oflags::CLONING == 0
            || self.prop_guards.contains(o.handle(), &pi.name, G_REINIT)
    }

    /// Clears `IS_PROP_REINITABLE` after a readonly property was written
    /// during cloning.
    fn consume_reinit(&mut self, o: &Obj, pi: &PropInfo) {
        if pi.flags & flags::READONLY != 0
            && object::data(o).flags.get() & oflags::CLONING != 0
            && !self.prop_guards.contains(o.handle(), &pi.name, G_REINIT)
        {
            self.prop_guards
                .insert(o.handle(), pi.name.clone(), G_REINIT);
        }
    }

    /// Forgets the reinitialization markers of an object.
    fn clear_reinit(&mut self, o: &Obj) {
        // (No guard at all, the common case: nothing to look for, and the
        // class's properties need not be scanned for a readonly one.)
        if self.prop_guards.is_empty() {
            return;
        }
        if object::class_of(o).props.iter().any(|p| p.is_readonly()) {
            let h = o.handle();
            self.prop_guards.retain(|k| !(k.0 == h && k.2 == G_REINIT));
        }
    }

    /// Coerces a value for a typed property.
    pub(crate) fn coerce_prop(
        &mut self,
        o: Option<&Obj>,
        pi: &PropInfo,
        v: Value,
    ) -> VmResult<Value> {
        if pi.ty.is_none() {
            return Ok(v);
        }
        let strict = self.property_uses_strict_types();
        self.coerce_prop_with(o, pi, v, strict)
    }

    /// `property_uses_strict_types()` (`Zend/zend_object_handlers.c`):
    /// whether the running frame, `EG(current_execute_data)`, is user code
    /// of a file that declared `strict_types=1`. A builtin's own frame
    /// never is, so a property a builtin writes
    /// (`ReflectionProperty::setValue()`) is coerced whatever its caller
    /// declared.
    pub(crate) fn property_uses_strict_types(&self) -> bool {
        if self.zend_internal_on_top().is_some() {
            return false;
        }
        if self.running_bare_icall().is_some() {
            return false;
        }
        let top = self.frames.len() > self.zend_old_base;
        if top
            && self
                .frames
                .last()
                .is_some_and(|f| f.kind() == crate::vm::FrameKind::Builtin)
        {
            return false;
        }
        if self.zend_on_top() {
            // SAFETY: `zend_on_top` saw a live frame on C's ops.
            return unsafe { crate::zend_execute::frame_strict_pub(self.current_execute_data) };
        }
        self.frames
            .last()
            .is_some_and(|f| f.kind() != crate::vm::FrameKind::Builtin && f.code().strict_types)
    }

    /// `update_property()` (`Zend/zend_API.c`) for a static property's
    /// initializer: a typed one is checked against its type, strictly.
    pub(crate) fn static_initializer_checked(
        &mut self,
        sp: &crate::class::StaticProp,
        v: Value,
    ) -> VmResult<Value> {
        match &sp.ty {
            None => Ok(v),
            Some(ty) => {
                let pi = crate::typed_refs::static_prop_info(sp, ty.clone());
                self.coerce_prop_with(None, &pi, v, true)
            }
        }
    }

    /// [`Vm::coerce_prop`] with an explicit `strict_types` mode
    /// (`zend_verify_property_type(.., strict)`).
    pub(crate) fn coerce_prop_with(
        &mut self,
        o: Option<&Obj>,
        pi: &PropInfo,
        mut v: Value,
        strict: bool,
    ) -> VmResult<Value> {
        let Some(ty) = &pi.ty else {
            return Ok(v);
        };
        // The declaring class only for `self`/`parent`/`static` in the type
        // (a lookup by name, ~280 instructions, on every typed write of an
        // object; the error message names `pi.class` itself).
        let refs = ty.class_refs();
        let (decl, called) = if refs
            .classes
            .iter()
            .chain(refs.intersections.iter().flatten())
            .any(|c| !matches!(c, crate::types::ClassRef::Named(_)))
        {
            (
                self.class_by_name(&pi.class),
                o.map(|o| object::class_of(o).clone()),
            )
        } else {
            (None, None)
        };
        let ctx = TypeCtx {
            scope: decl.as_ref(),
            called: called.as_ref(),
            strict,
            internal_arg: None,
        };
        // (The declaration itself, not a copy: its lazily filled class
        // lookups and learned class stay for the next write.)
        if self.verify_type(ty, &mut v, &ctx)? {
            return Ok(v);
        }
        let tyname = ty.display(None, None, None);
        Err(self.make_throw(
            "TypeError",
            &format!(
                "Cannot assign {} to property {}::${} of type {tyname}",
                given_type(&v),
                pi.class,
                pi.name
            ),
        ))
    }

    /// `object_properties_load`: copies the members of an `__unserialize()`
    /// payload into an object (the SPL containers' extra properties).
    /// Declared properties are type-checked strictly; other keys become
    /// dynamic properties, with the "Creation of dynamic property"
    /// deprecation even when the property already exists.
    ///
    /// # Errors
    /// The `TypeError`/`Error` of a rejected member (earlier members stay
    /// loaded), or a throwing deprecation handler.
    pub fn object_properties_load(&mut self, o: &Obj, props: &ZArray) -> VmResult<()> {
        let cls = object::class_of(o).clone();
        for (k, v) in props {
            let declared = match k.kind() {
                KeyRef::Str(s) => Self::load_target(&cls, s),
                KeyRef::Int(_) => None,
            };
            if let Some(pi) = declared {
                self.load_declared(o, &cls, &pi, v)?;
                continue;
            }
            let shown = match k.kind() {
                KeyRef::Str(s) => {
                    ZStr::from(php_runtime::dump::unmangle_property_name(s.as_bytes()).1)
                }
                KeyRef::Int(i) => ZStr::from(i.to_string()),
            };
            if cls.flags & (cflags::NO_DYNAMIC_PROPERTIES | cflags::READONLY) != 0 {
                std::hint::cold_path();
                return Err(self.make_throw(
                    "Error",
                    &format!(
                        "Cannot create dynamic property {}::${}",
                        object::display_name(&cls.name),
                        shown.to_string_lossy()
                    ),
                ));
            }
            if cls.flags & cflags::ALLOW_DYNAMIC == 0 {
                self.deprecated(&format!(
                    "Creation of dynamic property {}::${} is deprecated",
                    crate::errors::diag(object::display_name(&cls.name).as_bytes()),
                    crate::errors::diag(shown.as_bytes())
                ))?;
            }
            let key = match k.kind() {
                KeyRef::Str(s) => s.clone(),
                KeyRef::Int(i) => ZStr::from(i.to_string()),
            };
            self.write_dynamic_prop(o, key, v.clone());
        }
        Ok(())
    }

    /// The declared, non-static property a (possibly mangled) member name
    /// of [`Vm::object_properties_load`] denotes.
    fn load_target(cls: &Rc<Class>, key: &ZStr) -> Option<Rc<PropInfo>> {
        let (cls_part, unmangled) = php_runtime::dump::unmangle_property_name(key.as_bytes());
        let n = ZStr::from(unmangled);
        match cls_part {
            Some(c) if c != b"*" => cls
                .props
                .iter()
                .find(|p| {
                    p.name == n
                        && p.class.as_bytes().eq_ignore_ascii_case(c)
                        && p.visibility() == flags::PRIVATE
                })
                .cloned(),
            _ => cls
                .prop_map
                .get(&n)
                .filter(|p| p.flags & flags::STATIC == 0)
                .cloned(),
        }
    }

    /// One declared member of [`Vm::object_properties_load`].
    fn load_declared(
        &mut self,
        o: &Obj,
        cls: &Rc<Class>,
        pi: &PropInfo,
        v: &Value,
    ) -> VmResult<()> {
        if pi.is_virtual() {
            std::hint::cold_path();
            return Err(self.make_throw(
                "Error",
                &format!(
                    "Cannot unserialize value for virtual property {}::${}",
                    cls.name.to_string_lossy(),
                    pi.name
                ),
            ));
        }
        let mut val = v.clone();
        if pi.ty.is_some() {
            let is_ref = v.ty_in(php_runtime::tymask::REFERENCE);
            let initialized = object::data(o)
                .slots
                .borrow()
                .get(pi.slot as usize)
                .is_some_and(Value::is_def);
            if pi.is_readonly() && (is_ref || initialized) {
                let msg = if is_ref {
                    "Cannot indirectly modify readonly property"
                } else {
                    "Cannot modify readonly property"
                };
                return Err(self.make_throw("Error", &format!("{msg} {}::${}", pi.class, pi.name)));
            }
            let checked = self.coerce_prop_with(Some(o), pi, v.deref(), true)?;
            if is_ref {
                // `zend_verify_prop_assignable_by_ref` checks the value; the
                // reference itself is stored.
                drop(checked);
            } else {
                val = checked;
            }
        }
        let old = object::data(o)
            .slots
            .borrow_mut()
            .get_mut(pi.slot as usize)
            .map(|slot| slot.replace(val));
        drop(old);
        Ok(())
    }

    /// Writes `$o->name = v`; returns the assigned value.
    pub(crate) fn write_property(&mut self, o: &Obj, name: &ZStr, v: Value) -> VmResult<Value> {
        Ok(self
            .write_property_ex(o, name, v, 0, true)?
            .unwrap_or(Value::Null))
    }

    /// `$o->name = v` with the exception `first` pending
    /// (`zend_std_write_property()` while `EG(exception)` is set): no PHP
    /// code runs (`zend_call_function()` returns at once), so where
    /// `__set()`, a set hook or a lazy object's initializer would have the
    /// value nothing is stored. Returns the exception to throw.
    #[cold]
    #[inline(never)]
    pub(crate) fn write_property_after_throw(
        &mut self,
        o: &Obj,
        name: &ZStr,
        v: Value,
        first: crate::vm::Throw,
    ) -> crate::vm::Throw {
        let d = object::data(o);
        let lazy = !d.not_lazy();
        let uninit = lazy
            && d.extra().is_some_and(|e| {
                e.lazy
                    .borrow()
                    .as_ref()
                    .is_some_and(|i| !i.initialized && !i.initializing)
            });
        if lazy && !uninit {
            // The instance a proxy has made.
            if let Ok(real) = self.lazy_object_for_write(o, name, LazyOp::Write) {
                if !Obj::ptr_eq(&real, o) {
                    return self.write_property_after_throw(&real, name, v, first);
                }
            }
        }
        let magic = d.class.magic.set.is_some() && self.has_magic(o, name, G_SET);
        // SAFETY: the scope is the class of a running function, alive for
        // this lookup.
        let scope = self.scope_ptr().map(|p| unsafe { &*p });
        let calls = match self.lookup_prop_ref(&d.class, name, scope) {
            PropLookupRef::Found(pi) => match &pi.hooks {
                Some(h) if h.set.is_some() && !self.in_hook(pi, o) => {
                    pi.flags & flags::SET_MASK == 0 || self.has_set_access(pi)
                }
                _ => {
                    let idx = pi.slot as usize;
                    d.slots.borrow().get(idx).is_some_and(Value::is_undef)
                        && (uninit || (magic && !d.slot_uninit(idx, pi.ty.is_some())))
                }
            },
            PropLookupRef::Inaccessible(_) => magic,
            PropLookupRef::NotFound => {
                (uninit || magic)
                    && !d
                        .dynamic
                        .borrow()
                        .as_ref()
                        .is_some_and(|t| t.get_str(name).is_some())
            }
        };
        if calls {
            return first;
        }
        self.go_on_after_throw(first, |vm| vm.write_property_assign(o, name, v, false))
    }

    /// Writes `$o->name = v`, skipping the result clone when `!need_result`.
    pub(crate) fn write_property_assign(
        &mut self,
        o: &Obj,
        name: &ZStr,
        v: Value,
        need_result: bool,
    ) -> VmResult<Option<Value>> {
        self.write_property_ex(o, name, v, 0, need_result)
    }

    /// [`Vm::write_property`] from an assignment walk, whose `o` is a
    /// temporary handle the walk owns: lets the typed-property path tell
    /// when user code run by the coercion (`__toString`) released the
    /// last real holder of the object (`zend_std_write_property`'s
    /// `GC_ADDREF(zobj)` / `GC_DELREF(zobj) == 0` check).
    pub(crate) fn write_property_walk(
        &mut self,
        o: &Obj,
        name: &ZStr,
        v: Value,
    ) -> VmResult<Value> {
        Ok(self
            .write_property_ex(o, name, v, 1, true)?
            .unwrap_or(Value::Null))
    }

    /// [`Vm::write_property_walk`], skipping the result clone when `!need_result`.
    pub(crate) fn write_property_walk_assign(
        &mut self,
        o: &Obj,
        name: &ZStr,
        v: Value,
        need_result: bool,
    ) -> VmResult<Option<Value>> {
        self.write_property_ex(o, name, v, 1, need_result)
    }

    /// `zend_object_released_while_assigning_to_property_error`.
    #[cold]
    #[inline(never)]
    fn released_while_assigning(&mut self, pi: &PropInfo) -> crate::vm::Throw {
        self.make_throw(
            "Error",
            &format!(
                "Object was released while assigning to property {}::${}",
                pi.class, pi.name
            ),
        )
    }

    /// The first step of [`Vm::write_property_ex`]: `$o->name = v` stored
    /// straight into a plain declared slot ([`Vm::plain_property_slot`]),
    /// the result (a copy of `v`) when `need_result`; `Err(v)` when the
    /// property needs the full write. Inlined into the `ASSIGN_OBJ`
    /// handler, whose hot path it is.
    #[allow(clippy::inline_always)]
    #[inline(always)]
    pub(crate) fn write_plain_property(
        o: &Obj,
        name: &ZStr,
        v: Value,
        need_result: bool,
    ) -> Result<Option<Value>, Value> {
        if v.ty_in(php_runtime::tymask::REFERENCE) {
            return Err(v);
        }
        let data = object::data(o);
        let Some(slot) = Self::plain_property_slot(data, name, true, None) else {
            return Err(v);
        };
        let mut slots = data.slots.borrow_mut();
        let Some(cell) = slots.get_mut(slot) else {
            return Err(v);
        };
        let ret = if need_result { Some(v.clone()) } else { None };
        let mut old = None;
        match cell.as_opt_mut() {
            Some(cur) => {
                if cur.is_plain() && v.is_plain() {
                    *cur = v;
                } else {
                    old = Some(std::mem::replace(cur, v));
                }
            }
            None => {
                *cell = v;
            }
        }
        drop(slots);
        drop(old);
        data.set_slot_unset(slot, false);
        Ok(ret)
    }

    /// `zend_std_write_property` of an object whose class declares no
    /// property at all, has no `__set` and lets properties be created (a
    /// `stdClass`): `v` stored in the property table, whatever the scope.
    /// The value is given back for any other object and for a property
    /// that holds a reference ([`Vm::write_property_ex`]'s).
    pub fn write_undeclared_property(o: &Obj, name: &ZStr, v: Value) -> Result<(), Value> {
        const KINDS: u32 = cflags::ALLOW_DYNAMIC
            | cflags::HAS_ANCESTOR_PRIVATE
            | cflags::READONLY
            | cflags::NO_DYNAMIC_PROPERTIES
            | cflags::ENUM;
        let data = object::data(o);
        let cls = &data.class;
        if cls.flags & KINDS != cflags::ALLOW_DYNAMIC
            || !cls.prop_map.is_empty()
            || !cls.static_map.is_empty()
            || !cls.std_props()
            || cls.magic.set.is_some()
            || !data.not_lazy()
            || name.as_bytes().first() == Some(&0)
        {
            return Err(v);
        }
        let old = {
            let mut dynp = data.dynamic.borrow_mut();
            let t = dynp
                .get_or_insert_with(php_runtime::ZArray::init)
                .make_mut();
            match t.get_str_mut(name) {
                Some(slot) => {
                    if matches!(
                        slot.ty(),
                        php_runtime::ty::UNDEF | php_runtime::ty::REFERENCE
                    ) {
                        return Err(v);
                    }
                    Some(slot.replace(v))
                }
                None => t.insert(ArrayKey::Str(name.clone()), v),
            }
        };
        // (Its destructor may run: the table is no longer borrowed.)
        drop(old);
        Ok(())
    }

    /// [`Vm::write_property`]; `caller_temps` counts the handles to `o`
    /// the caller holds only as temporaries; when `!need_result` the assigned
    /// value is moved directly into storage with no extra clone/drop.
    #[allow(clippy::too_many_lines)]
    fn write_property_ex(
        &mut self,
        o: &Obj,
        name: &ZStr,
        v: Value,
        caller_temps: usize,
        need_result: bool,
    ) -> VmResult<Option<Value>> {
        let v = match Self::write_plain_property(o, name, v, need_result) {
            Ok(ret) => return Ok(ret),
            Err(v) => v,
        };
        // The lazy-object init runs only for objects that can be lazy:
        // with the LAZY flag clear the state is stably `None` (every
        // writer brackets its change with the flag), so
        // `lazy_object_for_write` would only clone the handle and
        // return it — skipping the call is equivalent minus the clone
        // pair. `fast` also says `lazy_target` does not exist below,
        // which the two `temps` counts reflect.
        let caller = o;
        let mut data = object::data(caller);
        let fast = data.not_lazy();
        let lazy_target;
        let o: &Obj = if fast {
            caller
        } else {
            lazy_target = self.lazy_object_for_write(caller, name, LazyOp::Write)?;
            data = object::data(&lazy_target);
            &lazy_target
        };
        // Borrowed, not cloned: nothing below moves `cls`.
        let cls = &data.class;
        if let Some(f) = cls.hooks.as_ref().and_then(|h| h.write_property) {
            if f(self, o, name, &v)? {
                return Ok(need_result.then_some(v));
            }
        }
        let scope_ptr = if cls.flags & cflags::HAS_ANCESTOR_PRIVATE == 0
            && cls.prop_map.is_empty()
            && cls.static_map.is_empty()
        {
            None
        } else {
            self.scope_ptr()
        };
        // SAFETY: `scope_ptr` points to a `Class` alive for this lookup.
        let scope_ref = scope_ptr.map(|p| unsafe { &*p });
        let found = if cls.prop_map.is_empty()
            && (cls.flags & cflags::HAS_ANCESTOR_PRIVATE == 0
                || scope_ref
                    .is_none_or(|s| std::ptr::eq(s, Rc::as_ptr(cls)) || s.prop_map.is_empty()))
        {
            PropLookup::NotFound
        } else {
            match self.lookup_prop_ref(cls, name, scope_ref) {
                PropLookupRef::Found(pi) => {
                    // Fast inline declared-slot write for plain accessible
                    // non-hooked/non-readonly/non-asym/untyped properties
                    // without cloning `Rc<PropInfo>` (or `v` when `!need_result`).
                    if pi.hooks.is_none()
                        && pi.ty.is_none()
                        && pi.flags & (flags::READONLY | flags::SET_MASK) == 0
                        && !v.ty_in(php_runtime::tymask::REFERENCE)
                    {
                        let idx = pi.slot as usize;
                        let (cur_defined, is_ref) = {
                            let s = &data.slots.borrow()[idx];
                            (s.is_def(), s.is_reference())
                        };
                        if !is_ref && (cur_defined || cls.magic.set.is_none()) {
                            let ret = if need_result { Some(v.clone()) } else { None };
                            data.set_slot_unset(idx, false);
                            let old = {
                                let mut slots = data.slots.borrow_mut();
                                slots[idx].replace(v)
                            };
                            drop(old);
                            return Ok(ret);
                        }
                    }
                    PropLookup::Found(pi.clone())
                }
                PropLookupRef::Inaccessible(pi) => PropLookup::Inaccessible(pi.clone()),
                PropLookupRef::NotFound => PropLookup::NotFound,
            }
        };
        match found {
            PropLookup::Found(pi) => {
                if let Some(h) = pi.hooks.clone() {
                    if !self.in_hook(&pi, o) {
                        if let Some(sh) = &h.set {
                            if pi.flags & flags::SET_MASK != 0 && !self.has_set_access(&pi) {
                                let cn = cls.name.clone();
                                return Err(self.asym_error(&cn, &pi, "modify"));
                            }
                            let ret = if need_result { Some(v.clone()) } else { None };
                            self.call_hook(o, sh, &pi, vec![v])?;
                            return Ok(ret);
                        }
                        if pi.is_virtual() {
                            std::hint::cold_path();
                            return Err(self.virtual_error(
                                o,
                                &pi,
                                "Cannot write to get-only virtual property",
                            ));
                        }
                    } else if pi.is_virtual() {
                        std::hint::cold_path();
                        return Err(self.virtual_error(
                            o,
                            &pi,
                            "Must not write to virtual property",
                        ));
                    }
                }
                let backing;
                let o = if pi.hooks.is_some() {
                    backing = self.lazy_backing(o, &pi)?;
                    data = object::data(&backing);
                    &backing
                } else {
                    o
                };
                let idx = pi.slot as usize;
                let cur_defined = data.slots.borrow()[idx].is_def();
                let magic_ok = !cur_defined && !data.slot_uninit(idx, pi.ty.is_some());
                if magic_ok && self.has_magic(o, name, G_SET) {
                    let r = self.magic_write(o, name, v)?;
                    return Ok(need_result.then_some(r));
                }
                self.check_write_access(o, &pi, cur_defined, "modify")?;
                // Handles held only by this call chain: the caller's
                // temporaries, the hooked `backing`, and `lazy_target`
                // when the object could be lazy.
                let release_check = caller_temps > 0
                    && pi.ty.is_some()
                    && v.ty_in(php_runtime::tymask::OBJECT)
                    && Obj::ptr_eq(caller, o);
                let temps = caller_temps + usize::from(!fast) + usize::from(pi.hooks.is_some());
                let rc_before = o.refcount();
                let (typed_ref, v) = self.typed_prop_write(o, &pi, v)?;
                if release_check {
                    let rc_after = o.refcount();
                    if rc_after < rc_before && (rc_after as usize) <= temps {
                        std::hint::cold_path();
                        return Err(self.released_while_assigning(&pi));
                    }
                }
                data.set_slot_unset(idx, false);
                self.consume_reinit(o, &pi);
                if let Some(r) = typed_ref {
                    let res = self.assign_ref(&r, v)?;
                    return Ok(need_result.then_some(res));
                }
                let ret = if need_result { Some(v.clone()) } else { None };
                let old = {
                    let mut slots = data.slots.borrow_mut();
                    let slot = &mut slots[idx];
                    if let Some(r) = slot.as_php_ref() {
                        Some(r.replace(v))
                    } else {
                        slot.replace(v)
                    }
                };
                drop(old);
                Ok(ret)
            }
            PropLookup::Inaccessible(pi) => {
                if self.has_magic(o, name, G_SET) {
                    let r = self.magic_write(o, name, v)?;
                    return Ok(need_result.then_some(r));
                }
                if pi.flags & flags::READONLY != 0 && pi.visibility() == flags::PUBLIC {
                    std::hint::cold_path();
                    return Err(self.make_throw(
                        "Error",
                        &format!(
                            "Cannot modify readonly property {}::${}",
                            cls.name.to_string_lossy(),
                            pi.name
                        ),
                    ));
                }
                Err(self.inaccessible_error(cls, &pi, "access"))
            }
            PropLookup::NotFound => {
                match self.undeclared_prop_check(cls, name, cls.magic.set.is_some(), scope_ref)? {
                    Undeclared::Dynamic => {}
                    Undeclared::Thrown(t) => {
                        return Err(self.write_property_after_throw(o, name, v, t));
                    }
                    Undeclared::Wrong => {
                        if self.has_magic(o, name, G_SET) {
                            let r = self.magic_write(o, name, v)?;
                            return Ok(need_result.then_some(r));
                        }
                        self.undeclared_prop_check(cls, name, false, scope_ref)?;
                        return Ok(need_result.then_some(v));
                    }
                }
                // Existing dynamic-property hot path in one table walk:
                // replace in place (moving `v` directly when `!need_result`),
                // dropping the old value after the borrow guard releases.
                let mut v_opt = Some(v);
                let mut ret = None;
                let replaced = {
                    let mut old = None;
                    let mut dynp = data.dynamic.borrow_mut();
                    let mut done = false;
                    if let Some(slot) = dynp.as_mut().and_then(|t| t.make_mut().get_str_mut(name)) {
                        let cur_ty = slot.ty();
                        if cur_ty != php_runtime::ty::UNDEF && cur_ty != php_runtime::ty::REFERENCE
                        {
                            let val = v_opt.take().unwrap();
                            if need_result {
                                ret = Some(val.clone());
                            }
                            old = Some(slot.replace(val));
                            done = true;
                        }
                    }
                    (done, old)
                };
                drop(replaced.1);
                if replaced.0 {
                    return Ok(ret);
                }
                let v = v_opt.take().unwrap();
                let key = ArrayKey::Str(name.clone());
                let exists = data
                    .dynamic
                    .borrow()
                    .as_ref()
                    .is_some_and(|t| t.contains_key(&key));
                if !exists {
                    if self.has_magic(o, name, G_SET) {
                        let r = self.magic_write(o, name, v)?;
                        return Ok(need_result.then_some(r));
                    }
                    let temps = caller_temps + usize::from(caller_temps > 0 && !fast);
                    if let Some(t) = self.check_dynamic_creation(o, name, temps)? {
                        self.add_dynamic_after_throw(o, key, v);
                        return Err(t);
                    }
                }
                if let Some(r) = crate::typed_refs::dynamic_typed_ref(o, &key) {
                    let res = self.assign_ref(&r, v)?;
                    return Ok(need_result.then_some(res));
                }
                let ret = if need_result { Some(v.clone()) } else { None };
                let old = {
                    let mut dynp = data.dynamic.borrow_mut();
                    let t = dynp
                        .get_or_insert_with(php_runtime::ZArray::init)
                        .make_mut();
                    match t.get_mut(&key).map(|v| v.kind()) {
                        Some(Kind::Reference(r)) => Some(r.replace(v)),
                        _ => t.insert(key, v),
                    }
                };
                drop(old);
                Ok(ret)
            }
        }
    }

    /// Whether a property `name` of `d` can only be a dynamic one that the
    /// standard handlers read and write, as every one of a `stdClass`: the
    /// class declares none and has no handlers of its own.
    #[inline]
    fn only_dynamic(d: &object::ObjectData, name: &ZStr) -> bool {
        let cls = &d.class;
        cls.prop_map.is_empty()
            && cls.static_map.is_empty()
            && cls.hooks.is_none()
            && cls.flags
                & (cflags::HAS_ANCESTOR_PRIVATE
                    | cflags::READONLY
                    | cflags::NO_DYNAMIC_PROPERTIES
                    | cflags::ENUM)
                == 0
            && d.not_lazy()
            && d.flags.get() & (oflags::PROP_ORDER | oflags::STALE_PROPS) == 0
            && name.as_bytes().first() != Some(&0)
    }

    /// `zend_std_write_property` of a property the object does not have
    /// yet, where nothing is to be asked or said: [`Self::only_dynamic`],
    /// dynamic properties allowed, no `__set()`. The result (a copy of `v`)
    /// when `need_result`; `Err(v)`, with nothing changed, when the
    /// property needs the full write.
    pub(crate) fn add_dynamic_property(
        o: &Obj,
        name: &ZStr,
        v: Value,
        need_result: bool,
    ) -> Result<Option<Value>, Value> {
        let d = object::data(o);
        if !Self::only_dynamic(d, name)
            || d.class.flags & cflags::ALLOW_DYNAMIC == 0
            || d.class.magic.set.is_some()
            || v.is_reference()
        {
            return Err(v);
        }
        let mut table = d.dynamic.borrow_mut();
        if table.as_ref().is_some_and(|t| t.get_str(name).is_some()) {
            return Err(v);
        }
        let ret = need_result.then(|| v.clone());
        table
            .get_or_insert_with(php_runtime::ZArray::init)
            .make_mut()
            .add_new_str(name.clone(), v);
        Ok(ret)
    }

    /// `zend_forbidden_dynamic_property` / `zend_deprecated_dynamic_property`
    /// (`Zend/zend_object_handlers.c`). The deprecation holds a reference to
    /// the object (`GC_ADDREF`); when the error handler released the last
    /// real one, the property cannot be created ("Cannot create dynamic
    /// property"). `temps` counts the handles to `o` this call chain holds
    /// only as temporaries (0 skips that check: unknown). An exception the
    /// handler throws does not stop the creation: it is `Ok(Some(_))`, the
    /// caller's to return once the property is there
    /// ([`Vm::add_dynamic_after_throw`]).
    pub(crate) fn check_dynamic_creation(
        &mut self,
        o: &Obj,
        name: &ZStr,
        temps: usize,
    ) -> VmResult<Option<crate::Throw>> {
        let cls = object::class_of(o).clone();
        if cls.flags & cflags::READONLY != 0 {
            std::hint::cold_path();
            return Err(self.make_throw(
                "Error",
                &format!(
                    "Cannot create dynamic property {}::${}",
                    object::display_name(&cls.name),
                    name.to_string_lossy()
                ),
            ));
        }
        if cls.is_enum() || cls.flags & cflags::NO_DYNAMIC_PROPERTIES != 0 {
            std::hint::cold_path();
            return Err(self.make_throw(
                "Error",
                &format!(
                    "Cannot create dynamic property {}::${}",
                    object::display_name(&cls.name),
                    name.to_string_lossy()
                ),
            ));
        }
        if cls.flags & cflags::ALLOW_DYNAMIC == 0 {
            let rc_before = o.refcount();
            let r = self.deprecated(&format!(
                "Creation of dynamic property {}::${} is deprecated",
                crate::errors::diag(cls.name.as_bytes()),
                crate::errors::diag(name.as_bytes())
            ));
            let rc_after = o.refcount();
            let released = temps > 0 && rc_after < rc_before && (rc_after as usize) <= temps;
            match r {
                Ok(()) => {}
                Err(t @ crate::Throw::Exception(_)) if !released => return Ok(Some(t)),
                Err(t) => return Err(t),
            }
            if released {
                std::hint::cold_path();
                return Err(self.make_throw(
                    "Error",
                    &format!(
                        "Cannot create dynamic property {}::${}",
                        cls.name,
                        name.to_string_lossy()
                    ),
                ));
            }
        }
        Ok(None)
    }

    /// The new dynamic property `key` when the error handler threw at its
    /// deprecation: added all the same (`zend_hash_add_new` after
    /// `zend_deprecated_dynamic_property`), unless the handler did.
    pub(crate) fn add_dynamic_after_throw(&mut self, o: &Obj, key: ArrayKey, v: Value) {
        let mut dynp = object::data(o).dynamic.borrow_mut();
        let t = dynp
            .get_or_insert_with(php_runtime::ZArray::init)
            .make_mut();
        if !t.contains_key(&key) {
            t.insert(key, v);
        }
    }

    /// `zend_std_get_property_ptr_ptr` with `BP_VAR_RW` on a missing
    /// dynamic property of an object without a usable `__get()`
    /// (`$o->p op= v`, `$o->p++`): the dynamic-property deprecation (or
    /// error) comes before the "Undefined property" warning, and the
    /// property is added as null before the operation, which then finds it
    /// defined (an error handler may also have set it). `None` when the
    /// regular read applies (native handlers, declared, existing, magic,
    /// lazy, mangled or static-named properties). `temps` as for
    /// [`Vm::check_dynamic_creation`].
    pub(crate) fn rw_create_dynamic(
        &mut self,
        o: &Obj,
        name: &ZStr,
        temps: usize,
    ) -> VmResult<Option<Value>> {
        let cls = object::class_of(o).clone();
        if cls.hooks.as_ref().is_some_and(|h| !h.std_prop(o, name))
            || cls.prop_map.contains_key(name)
            || name.as_bytes().first() == Some(&0)
            || cls.find_static(&name).is_some()
            || self.has_magic(o, name, G_GET)
            || !object::data(o).not_lazy()
        {
            return Ok(None);
        }
        let scope = self.scope();
        if !matches!(
            self.lookup_prop(&cls, name, scope.as_ref()),
            PropLookup::NotFound
        ) {
            return Ok(None);
        }
        let key = ArrayKey::Str(name.clone());
        let exists = object::data(o)
            .dynamic
            .borrow()
            .as_ref()
            .is_some_and(|t| t.contains_key(&key));
        if exists {
            return Ok(None);
        }
        if let Some(t) = self.check_dynamic_creation(o, name, temps)? {
            return Err(t);
        }
        self.undefined_property_warning(o, name)?;
        let d = object::data(o);
        let mut dynp = d.dynamic.borrow_mut();
        let t = dynp
            .get_or_insert_with(php_runtime::ZArray::init)
            .make_mut();
        Ok(Some(t.lookup(key).deref()))
    }

    /// The value `zend_std_get_property_ptr_ptr` with `BP_VAR_RW` points at
    /// for a name that a static property has: one notice, a missing property
    /// made before the warning of it, and the operation then works in the
    /// object's table ([`Vm::set_dynamic_value`]). With it the exception a
    /// handler threw meanwhile, which the operation goes on with. `None`
    /// when the name isn't such a one, or there is nothing to point at
    /// (`__get()` answers, or the handler made the property itself): the
    /// property is then read and written through its handlers.
    #[cold]
    #[inline(never)]
    fn static_named_value(
        &mut self,
        o: &Obj,
        name: &ZStr,
    ) -> VmResult<Option<(Value, Option<crate::vm::Throw>)>> {
        use crate::vm::Throw;
        let cls = object::class_of(o).clone();
        let scope = self.scope();
        if !(cls.has_static(name) || scope.as_ref().is_some_and(|s| s.has_static(name)))
            || cls.hooks.as_ref().is_some_and(|h| !h.std_prop(o, name))
            || !object::data(o).not_lazy()
            || !matches!(
                self.lookup_prop(&cls, name, scope.as_ref()),
                PropLookup::NotFound
            )
        {
            return Ok(None);
        }
        let silent = cls.magic.get.is_some();
        let mut first = match self.undeclared_prop_check(&cls, name, silent, scope.as_deref())? {
            Undeclared::Dynamic => None,
            Undeclared::Thrown(t) => Some(t),
            Undeclared::Wrong => return Ok(None),
        };
        let there = |o: &Obj| {
            let table = object::data(o).dynamic.borrow();
            Some(table.as_ref()?.get_str(name)?.deref())
        };
        if let Some(v) = there(o) {
            return Ok(Some((v, first)));
        }
        if self.has_magic(o, name, G_GET) {
            return Ok(None);
        }
        // (`obj_walk`'s handle, or the handler's.)
        if let Some(t) = first {
            match self.with_diagnostics_lost(|vm| vm.check_dynamic_creation(o, name, 1)) {
                Ok(_) => first = Some(t),
                Err(new) => return Err(self.assign_op_after_failed_read(t, Err(new))),
            }
        } else {
            first = self.check_dynamic_creation(o, name, 1)?;
            if first.is_none() {
                match self.undefined_property_warning(o, name) {
                    Ok(()) if there(o).is_some() => return Ok(None),
                    Ok(()) => {}
                    Err(t @ Throw::Exception(_)) => first = Some(t),
                    Err(t) => return Err(t),
                }
            }
        }
        self.add_dynamic_after_throw(o, ArrayKey::Str(name.clone()), Value::Null);
        Ok(there(o).map(|v| (v, first)))
    }

    /// `v` in the bucket of the dynamic property `name`, or in the reference
    /// it holds. Returns what is there then.
    fn set_dynamic_value(&mut self, o: &Obj, name: &ZStr, v: Value) -> VmResult<Value> {
        let held = {
            let table = object::data(o).dynamic.borrow();
            let v = table.as_ref().and_then(|t| t.get_str(name));
            v.and_then(|v| v.as_php_ref().cloned())
        };
        if let Some(r) = held {
            let done = self.assign_ref(&r, v);
            crate::gc::release_duplicate(Value::Reference(r));
            return done;
        }
        let old = {
            let mut table = object::data(o).dynamic.borrow_mut();
            let table = table.get_or_insert_with(php_runtime::ZArray::init);
            table
                .make_mut()
                .get_str_mut(name)
                .map(|s| s.replace(v.clone()))
        };
        drop(old);
        Ok(v)
    }

    /// `$o->name op= rhs` where a static property has the name; `None` as
    /// [`Vm::static_named_value`] says.
    pub(crate) fn assign_op_static_named(
        &mut self,
        o: &Obj,
        name: &ZStr,
        op: BinaryOp,
        rhs: &Value,
    ) -> VmResult<Option<Value>> {
        let Some((cur, first)) = self.static_named_value(o, name)? else {
            return Ok(None);
        };
        let rest = |vm: &mut Vm| match vm.assign_op_value(op, &cur, rhs) {
            Ok(v) => {
                cur.release();
                vm.set_dynamic_value(o, name, v)
            }
            Err(t) if crate::place::concats_in_place(op, &cur) => Err(t),
            Err(t) => {
                drop(cur);
                Err(vm.failed_assign_op_prop(o, name, t))
            }
        };
        match first {
            None => rest(self).map(Some),
            Some(t) => Err(self.go_on_after_throw(t, rest)),
        }
    }

    /// `++$o->name` and its like, as [`Vm::assign_op_static_named`]. The
    /// result is the value after it, `post` the one before.
    pub(crate) fn incdec_static_named(
        &mut self,
        o: &Obj,
        name: &ZStr,
        inc: bool,
        post: bool,
    ) -> VmResult<Option<Value>> {
        let Some((old, first)) = self.static_named_value(o, name)? else {
            return Ok(None);
        };
        let rest = |vm: &mut Vm| {
            let mut v = old.clone();
            let step = if inc {
                php_runtime::ops::increment(&mut v, vm)
            } else {
                php_runtime::ops::decrement(&mut v, vm)
            };
            step.map_err(|e| vm.rt_throw(e))?;
            let _guard = crate::typed_refs::IncDecGuard::new(inc, &old, &v);
            let new = vm.set_dynamic_value(o, name, v)?;
            Ok(if post { old } else { new })
        };
        match first {
            None => rest(self).map(Some),
            Some(t) => Err(self.go_on_after_throw(t, rest)),
        }
    }

    /// `get_property_ptr_ptr()` of a read-modify-write makes an unset
    /// property without a type null once it has warned: the write that
    /// follows finds it there, and no `__set()` is called.
    pub(crate) fn rw_define_unset(&mut self, o: &Obj, name: &ZStr) {
        let scope = self.scope();
        if let PropLookup::Found(pi) = self.lookup_prop(object::class_of(o), name, scope.as_ref()) {
            if pi.hooks.is_none() && pi.ty.is_none() && !self.has_magic(o, name, G_GET) {
                if let Some(slot) = object::data(o).slots.borrow_mut().get_mut(pi.slot as usize) {
                    if slot.is_undef() {
                        *slot = Value::Null;
                    }
                }
            }
        }
    }

    pub(crate) fn magic_write(&mut self, o: &Obj, name: &ZStr, v: Value) -> VmResult<Value> {
        let m = object::class_of(o).magic.set.clone().expect("__set");
        self.with_guard(o, name, G_SET, |vm| {
            vm.call_known_method(o, &m, &mut [Value::Str(name.clone()), v.clone()])
        })?;
        Ok(v)
    }

    /// Writes a dynamic property without checks (casts, internal use).
    pub(crate) fn write_dynamic_prop(&mut self, o: &Obj, name: ZStr, v: Value) {
        let d = object::data(o);
        let mut dynp = d.dynamic.borrow_mut();
        dynp.get_or_insert_with(php_runtime::ZArray::init)
            .make_mut()
            .insert(ArrayKey::Str(name), v);
    }

    /// Makes `$o->name` a reference and returns it.
    pub(crate) fn property_ref(&mut self, o: &Obj, name: &ZStr) -> VmResult<PhpRef> {
        match self
            .native_read_property(o, name, crate::ext::PropCtx::Ref)?
            .map(Value::into_owned)
        {
            Some(Owned::Reference(r)) => return Ok(r),
            // `get_property_ptr_ptr` NULL on a native property:
            // `read_property`'s temporary (`foreach ($el->classList as &$v)`
            // reaches the iterator's by-reference check).
            Some(v)
                if Self::native_prop_without_ptr(o, name) || Self::native_props_by_object(o) =>
            {
                return Ok(PhpRef::new(Value::from(v)))
            }
            _ => {}
        }
        // The slot of the real instance (a lazy proxy forwards).
        let lazy_target = self.lazy_object_for_write(o, name, LazyOp::Ref)?;
        if !Obj::ptr_eq(o, &lazy_target)
            && !self.prop_guards.contains(o.handle(), name, G_GET)
            && self.guard_active(&lazy_target, name, G_GET)
            && !object::class_of(&lazy_target).prop_map.contains_key(name)
            && !object::data(&lazy_target)
                .dynamic
                .borrow()
                .as_ref()
                .is_some_and(|table| table.get_str(name).is_some())
        {
            return self
                .read_property(&lazy_target, name, FetchMode::Read)
                .map(PhpRef::new);
        }
        let o = &lazy_target;
        if let Some(r) = self.uninit_typed_prop_ref(o, name)? {
            return Ok(r);
        }
        // The caller's handle (an `obj_walk` or `foreach` temporary) and
        // `lazy_target`.
        match self.property_container(o, name, PropCtx::Write, 2)? {
            PropContainer::Declared(idx) => {
                let r = {
                    let d = object::data(o);
                    let mut slots = d.slots.borrow_mut();
                    let slot = slots[idx].get_or_insert(Value::Null);
                    slot.make_ref()
                };
                self.add_slot_type_source(o, idx, &r);
                Ok(r)
            }
            PropContainer::Dynamic(key) => {
                let d = object::data(o);
                let mut dynp = d.dynamic.borrow_mut();
                let t = dynp
                    .get_or_insert_with(php_runtime::ZArray::init)
                    .make_mut();
                Ok(t.lookup(key).make_ref())
            }
            PropContainer::Value(v) => match v.into_owned() {
                Owned::Reference(r) => Ok(r),
                other => {
                    let other = Value::from(other);
                    Ok(PhpRef::new(other))
                }
            },
        }
    }

    /// The storage of a property for nested writes (`$o->a[] = 1`): the
    /// `BP_VAR_W` (`how`: or `BP_VAR_RW`, or `BP_VAR_UNSET` of
    /// `unset($o->a[1])`) fetch of `zend_fetch_property_address` —
    /// `get_property_ptr_ptr`, falling back to `read_property` for hooks,
    /// `__get()` and restricted properties.
    /// `caller_temps` counts the handles to `o` the caller chain holds only
    /// as temporaries (0: unknown; see [`Vm::check_dynamic_creation`]).
    pub(crate) fn property_container(
        &mut self,
        o: &Obj,
        name: &ZStr,
        how: PropCtx,
        caller_temps: usize,
    ) -> VmResult<PropContainer> {
        let rw = how == PropCtx::ReadWrite;
        let lazy_target = self.lazy_object_for_write(o, name, LazyOp::Ref)?;
        let o = &lazy_target;
        let cls = object::class_of(o).clone();
        let scope = self.scope();
        match self.lookup_prop(&cls, name, scope.as_ref()) {
            PropLookup::Found(pi) => {
                if let Some(h) = pi.hooks.clone() {
                    if !self.in_hook(&pi, o) {
                        return self.hooked_container(o, &pi, &h);
                    }
                    if pi.is_virtual() {
                        std::hint::cold_path();
                        return Err(self.virtual_error(
                            o,
                            &pi,
                            "Must not read from virtual property",
                        ));
                    }
                }
                let backing;
                let o = if pi.hooks.is_some() {
                    backing = self.lazy_backing(o, &pi)?;
                    &backing
                } else {
                    o
                };
                let idx = pi.slot as usize;
                let defined = object::data(o).slots.borrow()[idx].is_def();
                let uninit = !defined && object::data(o).slot_uninit(idx, pi.ty.is_some());
                let magic = !defined && !uninit && self.has_magic(o, name, G_GET);
                if !defined && how == PropCtx::Unset && (!magic || self.write_restricted(&pi)) {
                    // Nothing to unset in; an untyped property is null now.
                    if pi.ty.is_none() {
                        object::data(o).slots.borrow_mut()[idx] = Value::Null;
                    }
                    return Ok(PropContainer::Value(Value::Null));
                }
                if !defined && !magic && rw {
                    if pi.ty.is_some() {
                        std::hint::cold_path();
                        return Err(self.uninit_prop_error(&pi));
                    }
                    self.undefined_property_warning(o, name)?;
                    let d = object::data(o);
                    let mut slots = d.slots.borrow_mut();
                    if slots[idx].is_undef() {
                        slots[idx] = Value::Null;
                    }
                }
                // `read_property` with a write fetch: objects are handed
                // out as a copy (they may be modified), anything else may
                // not be modified indirectly.
                if self.write_restricted(&pi) {
                    let cur = object::data(o).slots.borrow()[idx]
                        .as_opt()
                        .map(Value::deref);
                    if let Some(Owned::Object(x)) = cur.map(Value::into_owned) {
                        return Ok(PropContainer::Value(Value::Object(x)));
                    }
                    return Err(self.indirect_modification_error(&pi));
                }
                if magic {
                    let mut c = self.magic_container(o, name)?;
                    if let PropContainer::Value(v) = &mut c {
                        self.verify_magic_get_result(&pi, v)?;
                    }
                    return Ok(c);
                }
                if !defined {
                    if let Some(ty) = &pi.ty {
                        if ty.mask & crate::types::mask::ARRAY == 0 && !ty.is_mixed() {
                            std::hint::cold_path();
                            return Err(self.uninit_prop_error(&pi));
                        }
                    }
                }
                Ok(PropContainer::Declared(idx))
            }
            PropLookup::Inaccessible(pi) => {
                if self.has_magic(o, name, G_GET) {
                    return self.magic_container(o, name);
                }
                Err(self.inaccessible_error(&cls, &pi, "access"))
            }
            PropLookup::NotFound => {
                let silent = cls.magic.get.is_some();
                match self.undeclared_prop_check(&cls, name, silent, scope.as_deref())? {
                    Undeclared::Dynamic => {}
                    // The property is made, then the opcode throws.
                    Undeclared::Thrown(t) => {
                        return Err(self.go_on_after_throw(t, |vm| {
                            vm.property_container(o, name, how, caller_temps).map(|c| {
                                if let PropContainer::Dynamic(key) = c {
                                    vm.add_dynamic_after_throw(o, key, Value::Null);
                                }
                            })
                        }));
                    }
                    Undeclared::Wrong => {
                        if self.has_magic(o, name, G_GET) {
                            return self.magic_container(o, name);
                        }
                        self.undeclared_prop_check(&cls, name, false, scope.as_deref())?;
                    }
                }
                let key = ArrayKey::Str(name.clone());
                let exists = object::data(o)
                    .dynamic
                    .borrow()
                    .as_ref()
                    .is_some_and(|t| t.contains_key(&key));
                if !exists {
                    if self.has_magic(o, name, G_GET) {
                        return self.magic_container(o, name);
                    }
                    // The caller's temporaries and `lazy_target`.
                    let temps = caller_temps + usize::from(caller_temps > 0);
                    if let Some(t) = self.check_dynamic_creation(o, name, temps)? {
                        self.add_dynamic_after_throw(o, key, Value::Null);
                        return Err(t);
                    }
                    if rw {
                        // `BP_VAR_RW` (`$o->a[0] .= v`); the walk then adds
                        // the property as null unless the handler set it.
                        self.undefined_property_warning(o, name)?;
                    }
                }
                Ok(PropContainer::Dynamic(key))
            }
        }
    }

    /// Whether the current scope may not modify `pi` in place (readonly,
    /// or set visibility denying access).
    fn write_restricted(&self, pi: &PropInfo) -> bool {
        pi.flags & flags::READONLY != 0
            || (pi.flags & flags::SET_MASK != 0 && !self.has_set_access(pi))
    }

    /// `zend_readonly_property_indirect_modification_error` /
    /// the "indirectly modify" set-visibility error.
    #[cold]
    fn indirect_modification_error(&mut self, pi: &PropInfo) -> crate::vm::Throw {
        if pi.flags & flags::READONLY != 0 {
            return self.make_throw(
                "Error",
                &format!(
                    "Cannot indirectly modify readonly property {}::${}",
                    object::display_name(&pi.class),
                    pi.name
                ),
            );
        }
        let cn = pi.class.clone();
        self.asym_error(&cn, pi, "indirectly modify")
    }

    /// "Typed property `C::$p` must not be accessed before initialization".
    #[cold]
    fn uninit_prop_error(&mut self, pi: &PropInfo) -> crate::vm::Throw {
        self.make_throw(
            "Error",
            &format!(
                "Typed property {}::${} must not be accessed before initialization",
                pi.class, pi.name
            ),
        )
    }

    /// A write fetch of a hooked property from outside its hooks
    /// (`zend_std_read_property` with `BP_VAR_W`/`BP_VAR_RW`): the `get`
    /// hook's result (or the backing value without one) must be a
    /// reference or an object.
    fn hooked_container(
        &mut self,
        o: &Obj,
        pi: &PropInfo,
        h: &crate::class::PropHooks,
    ) -> VmResult<PropContainer> {
        let v = self.hooked_write_fetch(o, pi, h)?;
        self.hooked_value_container(o, pi, v)
    }

    /// [`Vm::hooked_container`] of the value `v` the fetch gave.
    fn hooked_value_container(
        &mut self,
        o: &Obj,
        pi: &PropInfo,
        v: Value,
    ) -> VmResult<PropContainer> {
        match v.kind() {
            Kind::Object(_) | Kind::Reference(_) => Ok(PropContainer::Value(v)),
            _ => Err(self.make_throw(
                "Error",
                &format!(
                    "Indirect modification of {}::${} is not allowed",
                    object::display_name(&object::class_of(o).name),
                    pi.name
                ),
            )),
        }
    }

    /// The value a write fetch of a hooked property sees: the `get` hook's
    /// result, or the backing value when there is no `get` hook.
    fn hooked_write_fetch(
        &mut self,
        o: &Obj,
        pi: &PropInfo,
        h: &crate::class::PropHooks,
    ) -> VmResult<Value> {
        Ok(match &h.get {
            Some(g) => self.call_hook(o, g, pi, Vec::new())?,
            None if pi.is_virtual() => {
                std::hint::cold_path();
                return Err(self.virtual_error(
                    o,
                    pi,
                    "Cannot read from set-only virtual property",
                ));
            }
            None => {
                let b = self.lazy_backing(o, pi)?;
                let cur = object::data(&b).slots.borrow()[pi.slot as usize].clone();
                match cur.into_opt() {
                    Some(v) => v.deref(),
                    None => return Err(self.uninit_prop_error(pi)),
                }
            }
        })
    }

    fn magic_container(&mut self, o: &Obj, name: &ZStr) -> VmResult<PropContainer> {
        let v = self.call_magic_get(o, name)?;
        match v.into_owned() {
            Owned::Reference(r) => Ok(PropContainer::Value(Value::Reference(r))),
            Owned::Object(o2) => Ok(PropContainer::Value(Value::Object(o2))),
            other => {
                let other = Value::from(other);
                self.notice(&format!(
                    "Indirect modification of overloaded property {}::${} has no effect",
                    object::display_name(&object::class_of(o).name),
                    name.to_string_lossy()
                ))?;
                Ok(PropContainer::Value(other))
            }
        }
    }

    /// `ZEND_FE_FETCH_RW` over an object: an initialized readonly property
    /// that is not a reference yet cannot be iterated by reference.
    pub(crate) fn foreach_readonly_ref_check(&mut self, o: &Obj, name: &ZStr) -> VmResult<()> {
        let cls = object::class_of(o).clone();
        let scope = self.scope();
        let PropLookup::Found(pi) = self.lookup_prop(&cls, name, scope.as_ref()) else {
            return Ok(());
        };
        if !pi.is_readonly() || pi.hooks.is_some() {
            return Ok(());
        }
        let plain = matches!(
            object::data(o).slots.borrow().get(pi.slot as usize).and_then(Value::as_opt).map(Value::kind),
            Some(v) if !matches!(v, Kind::Reference(_))
        );
        if !plain {
            return Ok(());
        }
        Err(self.make_throw(
            "Error",
            &format!(
                "Cannot acquire reference to readonly property {}::${}",
                object::display_name(&pi.class),
                pi.name
            ),
        ))
    }

    /// `$o->name =& r`.
    pub(crate) fn assign_property_ref(
        &mut self,
        o: &Obj,
        name: &ZStr,
        r: Value,
    ) -> VmResult<Value> {
        if let Some(f) = object::class_of(o)
            .hooks
            .as_ref()
            .and_then(|h| h.get_property_ptr_ptr)
        {
            if Self::native_props_by_object(o) && crate::place::take_nonvar_ref(self.frames.len()) {
                return self.assign_native_nonvar_ref(o, name, r);
            }
            if f(self, o, name, &r)? {
                return Ok(r);
            }
        }
        let lazy_target = self.lazy_object_for_write(o, name, LazyOp::Ref)?;
        let o = &lazy_target;
        if crate::place::take_nonvar_ref(self.frames.len()) {
            return self.assign_property_nonvar_ref(o, name, r.deref());
        }
        if let Some(r) = self.assign_uninit_typed_prop_ref(o, name, &r)? {
            return Ok(r);
        }
        // A hooked property hands out a value (after running its `get`
        // hook), never its storage.
        if let Some((pi, h)) = self.hooked_outside_hook(o, name) {
            return Err(self.hooked_ref_error(o, &pi, &h)?);
        }
        if let Some(idx) = self.uninit_backing_slot_in_hook(o, name) {
            self.bind_slot_ref(o, idx, &r)?;
            let old = object::data(o).slots.borrow_mut()[idx].replace(r.clone());
            drop(old);
            return Ok(r);
        }
        let container = match self.property_container(o, name, PropCtx::Write, 0) {
            Ok(c) => c,
            Err(t) => {
                // The new property's deprecation threw, the property is
                // there as null: bound all the same (an existing dynamic
                // property gives no error).
                std::hint::cold_path();
                let mut dynp = object::data(o).dynamic.borrow_mut();
                if let Some(v) = dynp
                    .as_mut()
                    .and_then(|d| d.make_mut().get_mut(&ArrayKey::Str(name.clone())))
                {
                    if v.is_null() {
                        v.set(r);
                    }
                }
                return Err(t);
            }
        };
        match container {
            PropContainer::Declared(idx) => {
                self.bind_slot_ref(o, idx, &r)?;
                let d = object::data(o);
                let old = d.slots.borrow_mut()[idx].replace(r.clone());
                drop(old);
                Ok(r)
            }
            PropContainer::Dynamic(key) => {
                let d = object::data(o);
                let old = d
                    .dynamic
                    .borrow_mut()
                    .get_or_insert_with(php_runtime::ZArray::init)
                    .make_mut()
                    .insert(key, r.clone());
                drop(old);
                Ok(r)
            }
            // Hooks and `__get()` hand out a value, not the storage.
            PropContainer::Value(_) => {
                Err(self.make_throw("Error", "Cannot assign by reference to overloaded object"))
            }
        }
    }

    /// The error of an assignment by reference to a hooked property, which
    /// has no place to bind (`zend_assign_to_property_reference()`): the
    /// `get` hook's value may already have raised one, which comes first.
    #[cold]
    fn hooked_ref_error(
        &mut self,
        o: &Obj,
        pi: &PropInfo,
        h: &crate::class::PropHooks,
    ) -> VmResult<crate::Throw> {
        // (What the hook itself throws stays the only error.)
        let v = self.hooked_write_fetch(o, pi, h)?;
        let first = self.hooked_value_container(o, pi, v).err();
        let first = match first {
            Some(e) if h.get.is_none() => return Err(e),
            first => first,
        };
        let e = self.make_throw("Error", "Cannot assign by reference to overloaded object");
        if let (crate::Throw::Exception(new), Some(crate::Throw::Exception(prev))) = (&e, &first) {
            crate::exceptions::chain_previous(new, prev);
        }
        Ok(e)
    }

    /// [`Vm::assign_property_nonvar_ref`] for a name the native handlers may
    /// have a place of their own for (`ARRAY_AS_PROPS`).
    #[cold]
    #[inline(never)]
    fn assign_native_nonvar_ref(&mut self, o: &Obj, name: &ZStr, v: Value) -> VmResult<Value> {
        let place = self.native_read_property(o, name, PropCtx::Write)?;
        match place.map(Value::into_owned) {
            Some(Owned::Reference(place)) => {
                self.notice("Only variables should be assigned by reference")?;
                self.assign_ref(&place, v.deref())
            }
            Some(_) => {
                Err(self.make_throw("Error", "Cannot assign by reference to overloaded object"))
            }
            None => self.assign_property_nonvar_ref(o, name, v.deref()),
        }
    }

    /// `$o->name =& f()` where `f()` returned a value
    /// (`zend_assign_to_property_reference` with `ZEND_RETURNS_FUNCTION`):
    /// the property is fetched for writing first, so a hook or `__get()`
    /// handing out a value throws "Cannot assign by reference to
    /// overloaded object"; a real slot gets the "Only variables should be
    /// assigned by reference" notice and an assignment by value
    /// (`zend_wrong_assign_to_variable_reference`).
    #[cold]
    #[inline(never)]
    fn assign_property_nonvar_ref(&mut self, o: &Obj, name: &ZStr, v: Value) -> VmResult<Value> {
        if let Some((pi, h)) = self.hooked_outside_hook(o, name) {
            return Err(self.hooked_ref_error(o, &pi, &h)?);
        }
        // An uninitialized typed slot is handed out as is for writes
        // (`zend_std_get_property_ptr_ptr`).
        let slot_ready = self.uninit_backing_slot_in_hook(o, name).is_some()
            || self.uninit_typed_slot(o, name).is_some();
        let new_dynamic = if slot_ready {
            None
        } else {
            match self.property_container(o, name, PropCtx::Write, 0)? {
                PropContainer::Declared(_) => None,
                PropContainer::Dynamic(key) => Some(key),
                PropContainer::Value(_) => {
                    std::hint::cold_path();
                    return Err(
                        self.make_throw("Error", "Cannot assign by reference to overloaded object")
                    );
                }
            }
        };
        self.notice("Only variables should be assigned by reference")?;
        // A dynamic property that does not exist yet was already checked
        // (and its creation deprecation raised) by the fetch.
        let new_dynamic = new_dynamic.filter(|key| {
            !object::data(o)
                .dynamic
                .borrow()
                .as_ref()
                .is_some_and(|t| t.contains_key(key))
        });
        let Some(key) = new_dynamic else {
            return self.write_property(o, name, v);
        };
        let old = object::data(o)
            .dynamic
            .borrow_mut()
            .get_or_insert_with(php_runtime::ZArray::init)
            .make_mut()
            .insert(key, v.clone());
        drop(old);
        Ok(v)
    }

    /// The accessible hooked property `name` when accessed from outside
    /// its hooks.
    fn hooked_outside_hook(
        &self,
        o: &Obj,
        name: &ZStr,
    ) -> Option<(Rc<PropInfo>, Rc<crate::class::PropHooks>)> {
        let cls = object::class_of(o).clone();
        let scope = self.scope();
        let PropLookup::Found(pi) = self.lookup_prop(&cls, name, scope.as_ref()) else {
            return None;
        };
        let h = pi.hooks.clone()?;
        (!self.in_hook(&pi, o)).then_some((pi, h))
    }

    /// The slot of an uninitialized typed backing value accessed from its
    /// own hook (`$this->prop = &$x` inside a hook binds it).
    fn uninit_backing_slot_in_hook(&self, o: &Obj, name: &ZStr) -> Option<usize> {
        let cls = object::class_of(o).clone();
        let scope = self.scope();
        let PropLookup::Found(pi) = self.lookup_prop(&cls, name, scope.as_ref()) else {
            return None;
        };
        if pi.hooks.is_none()
            || pi.is_virtual()
            || pi.ty.is_none()
            || pi.flags & (flags::READONLY | flags::SET_MASK) != 0
            || !self.in_hook(&pi, o)
        {
            return None;
        }
        let idx = pi.slot as usize;
        object::data(o).slots.borrow()[idx]
            .is_undef()
            .then_some(idx)
    }

    /// `unset($o->name)`.
    pub(crate) fn unset_property(&mut self, o: &Obj, name: &ZStr) -> VmResult<()> {
        let d = object::data(o);
        if Self::only_dynamic(d, name) && d.class.magic.unset.is_none() {
            let old = {
                let mut table = d.dynamic.borrow_mut();
                let key = ArrayKey::Str(name.clone());
                table.as_mut().and_then(|t| t.make_mut().remove(&key))
            };
            drop(old);
            return Ok(());
        }
        let lazy_target = self.lazy_object_for_write(o, name, LazyOp::Unset)?;
        let o = &lazy_target;
        let cls = object::class_of(o).clone();
        if let Some(f) = cls.hooks.as_ref().and_then(|h| h.unset_property) {
            if f(self, o, name)? {
                return Ok(());
            }
        }
        let scope = self.scope();
        match self.lookup_prop(&cls, name, scope.as_ref()) {
            PropLookup::Found(pi) => {
                if pi.hooks.is_some() {
                    std::hint::cold_path();
                    return Err(self.virtual_error(o, &pi, "Cannot unset hooked property"));
                }
                let idx = pi.slot as usize;
                let defined = object::data(o).slots.borrow()[idx].is_def();
                // `IS_PROP_UNINIT`: never initialized nor unset since.
                let uninit = !defined && object::data(o).slot_uninit(idx, pi.ty.is_some());
                // `zend_std_unset_property`: the readonly / set-visibility
                // checks apply unless `__unset()` takes over.
                if pi.flags & (flags::READONLY | flags::SET_MASK) != 0
                    && (defined || uninit || !self.has_magic(o, name, G_UNSET))
                {
                    self.check_write_access(o, &pi, defined, "unset")?;
                }
                if !defined && !uninit && self.has_magic(o, name, G_UNSET) {
                    return self.magic_unset(o, name);
                }
                if defined {
                    // A dynamic property's creation built the property
                    // table (`rebuild_object_properties`).
                    object::note_dynamic_property_table(object::data(o));
                }
                // Unsetting clears `IS_PROP_UNINIT` (`__get()` & co. apply
                // from now on).
                let old = object::data(o).slots.borrow_mut()[idx].take();
                object::data(o).set_slot_unset(idx, true);
                let Some(old_value) = &old else {
                    object::data(o).set_slot_kept_uninit(idx, false);
                    return Ok(());
                };
                // `zval_ptr_dtor` of the unset property: a possible root
                // when it stays referenced.
                crate::gc::possible_root(old_value);
                let d = object::data(o);
                if !object::begin_stale_count(d) {
                    drop(old);
                    object::note_declared_unset(d);
                    return Ok(());
                }
                self.unset_slot_release(o, old)
            }
            PropLookup::Inaccessible(pi) => {
                if self.has_magic(o, name, G_UNSET) {
                    return self.magic_unset(o, name);
                }
                Err(self.inaccessible_error(&cls, &pi, "access"))
            }
            PropLookup::NotFound => {
                let silent = cls.magic.unset.is_some();
                match self.undeclared_prop_check(&cls, name, silent, scope.as_deref())? {
                    Undeclared::Dynamic => {}
                    Undeclared::Thrown(t) => {
                        return Err(self.go_on_after_throw(t, |vm| vm.unset_property(o, name)));
                    }
                    Undeclared::Wrong => {
                        if self.has_magic(o, name, G_UNSET) {
                            return self.magic_unset(o, name);
                        }
                        self.undeclared_prop_check(&cls, name, false, scope.as_deref())?;
                        return Ok(());
                    }
                }
                let key = ArrayKey::Str(name.clone());
                let old = {
                    let d = object::data(o);
                    let mut dynp = d.dynamic.borrow_mut();
                    dynp.as_mut().and_then(|t| t.make_mut().remove(&key))
                };
                if old.is_some() {
                    object::forget_dynamic_prop_order(object::data(o), &key);
                }
                if old.is_none() && self.has_magic(o, name, G_UNSET) {
                    return self.magic_unset(o, name);
                }
                drop(old);
                Ok(())
            }
        }
    }

    /// Releases the old value of a declared slot just unset while the
    /// object's property table still counts it ([`object::begin_stale_count`]):
    /// destructors the release queued run now, inside the unset, as
    /// `zval_ptr_dtor` runs them in `zend_std_unset_property`.
    #[cold]
    #[inline(never)]
    fn unset_slot_release(&mut self, o: &Obj, old: Option<Value>) -> VmResult<()> {
        drop(old);
        let r = if object::has_pending_destructors() {
            self.run_pending_destructors()
        } else {
            Ok(())
        };
        object::end_stale_count(object::data(o));
        r
    }

    fn magic_unset(&mut self, o: &Obj, name: &ZStr) -> VmResult<()> {
        let m = object::class_of(o).magic.unset.clone().expect("__unset");
        self.with_guard(o, name, G_UNSET, |vm| {
            vm.call_known_method(o, &m, &mut [Value::Str(name.clone())])
        })?;
        Ok(())
    }

    /// `isset($o->name)` / `empty($o->name)`.
    pub(crate) fn has_property(&mut self, o: &Obj, name: &ZStr, empty: bool) -> VmResult<bool> {
        let data = object::data(o);
        if let Some(slot) = Self::plain_property_slot(data, name, false, None) {
            let slots = data.slots.borrow();
            if let Some(v) = slots.get(slot).and_then(Value::as_opt) {
                return if empty {
                    Ok(match v.kind() {
                        Kind::Undef | Kind::Null => true,
                        Kind::Bool(b) => !*b,
                        Kind::Int(i) => *i == 0,
                        Kind::Float(f) if !f.is_nan() => *f == 0.0,
                        Kind::Str(s) => s.is_empty() || s.as_bytes() == b"0",
                        Kind::Array(a) => a.is_empty(),
                        _ => !self.to_bool(v)?,
                    })
                } else {
                    Ok(!v.is_null())
                };
            }
        }
        let lazy_target = if data.not_lazy() {
            o.clone()
        } else {
            let (target, went_on) = self.lazy_object_past(o, name, LazyOp::Isset)?;
            // (`zend_std_has_property()` sets the guard before it asks the
            // initialized object: its `__isset()` isn't called.)
            if went_on && self.has_magic(&target, name, G_ISSET) {
                return self.with_guard(&target, name, G_ISSET, |vm| {
                    vm.has_property(&target, name, empty)
                });
            }
            target
        };
        let o = &lazy_target;
        let cls = object::class_of(o).clone();
        if let Some(f) = cls.hooks.as_ref().and_then(|h| h.has_property) {
            // The hook answers "set / not empty"; callers want "is empty"
            // for `empty()`.
            let saved = std::mem::replace(&mut self.prop_ctx, crate::ext::PropCtx::Isset);
            let r = f(self, o, name, empty);
            self.prop_ctx = saved;
            if let Some(r) = r? {
                return Ok(if empty { !r } else { r });
            }
        }
        // The calling scope only matters to the lookup for a property that
        // is not public or a class with an ancestor's private one
        // (`lookup_prop_ref`): a dynamic or public property skips the walk.
        let needs_scope = cls.flags & cflags::HAS_ANCESTOR_PRIVATE != 0
            || cls
                .prop_map
                .get(name)
                .is_some_and(|pi| pi.visibility() != flags::PUBLIC);
        let scope = if needs_scope { self.scope() } else { None };
        let direct: Option<Option<Value>> = match self.lookup_prop(&cls, name, scope.as_ref()) {
            PropLookup::Found(pi) => {
                if let Some(h) = pi.hooks.clone() {
                    match &h.get {
                        None if pi.is_virtual() => {
                            std::hint::cold_path();
                            return Err(self.virtual_error(
                                o,
                                &pi,
                                "Cannot read from set-only virtual property",
                            ));
                        }
                        Some(g) if !self.in_hook(&pi, o) => {
                            let v = self.call_hook(o, g, &pi, Vec::new())?.deref();
                            return Ok(if empty {
                                !self.to_bool(&v)?
                            } else {
                                !v.is_null()
                            });
                        }
                        Some(_) if pi.is_virtual() => {
                            std::hint::cold_path();
                            return Err(self.virtual_error(
                                o,
                                &pi,
                                "Must not read from virtual property",
                            ));
                        }
                        _ => {}
                    }
                }
                let idx = pi.slot as usize;
                let v = object::data(o).slots.borrow()[idx].clone();
                match v.into_opt() {
                    Some(v) => Some(Some(v.deref())),
                    // Uninitialized typed properties skip `__isset()`.
                    None if object::data(o).slot_uninit(idx, pi.ty.is_some()) => {
                        return Ok(empty);
                    }
                    None => None,
                }
            }
            PropLookup::Inaccessible(_) => None,
            // A static property of the name that the scope has no access to
            // hides a dynamic one.
            PropLookup::NotFound
                if !cls.static_map.is_empty() && self.hidden_by_static(&cls, name)? =>
            {
                None
            }
            PropLookup::NotFound => object::data(o)
                .dynamic
                .borrow()
                .as_ref()
                .and_then(|t| t.get(&ArrayKey::Str(name.clone())).map(|v| Some(v.deref()))),
        };
        if let Some(Some(v)) = direct {
            return Ok(if empty {
                !self.to_bool(&v)?
            } else {
                !v.is_null()
            });
        }
        if self.has_magic(o, name, G_ISSET) {
            return self.magic_isset(o, name, empty);
        }
        Ok(empty)
    }

    #[cold]
    fn hidden_by_static(&mut self, cls: &Class, name: &ZStr) -> VmResult<bool> {
        let scope = self.scope();
        let found = self.undeclared_prop_check(cls, name, true, scope.as_deref())?;
        Ok(matches!(found, Undeclared::Wrong))
    }

    /// The `__isset()` half of the generic `isset()`/`empty()` walk, out
    /// for the property-cache magic route (see
    /// [`Vm::prop_cache_magic_isset`]).
    pub(crate) fn magic_isset(&mut self, o: &Obj, name: &ZStr, empty: bool) -> VmResult<bool> {
        let m = object::class_of(o).magic.isset.clone().expect("__isset");
        // `zend_std_has_property` keeps `IN_ISSET` set until it is done,
        // so for `empty()` the `__get()` it calls after a true
        // `__isset()` runs inside the isset guard: a `??` or `isset()`
        // of the same property in that `__get()` does not call
        // `__isset()` again.
        self.with_guard(o, name, G_ISSET, |vm| {
            let r = vm.call_known_method(o, &m, &mut [Value::Str(name.clone())])?;
            let set = vm.to_bool(&r)?;
            if !empty {
                return Ok(set);
            }
            if !set {
                return Ok(true);
            }
            if let Some(v) = vm.materialised_prop(o, name) {
                return Ok(!vm.to_bool(&v)?);
            }
            if vm.has_magic(o, name, G_GET) {
                let v = vm.call_magic_get(o, name)?;
                return Ok(!vm.to_bool(&v.deref())?);
            }
            Ok(true)
        })
    }

    // ------------------------------------------------------------------
    // Instantiation and conversions
    // ------------------------------------------------------------------

    /// Default slot values of a class (evaluated once).
    pub(crate) fn class_defaults(&mut self, cls: &Rc<Class>) -> VmResult<Vec<Value>> {
        if let Some(d) = cls.defaults.borrow().as_deref() {
            return Ok(object::copy_slots(d));
        }
        if cls.flags & cflags::HAS_CODE_DEFAULTS != 0 {
            if let Some(p) = cls.parent.as_ref().filter(|p| p.awaits_update()) {
                self.class_defaults(p)?;
            }
        }
        if let Some(Some(update)) = cls.update.get() {
            return self.class_defaults_again(cls, update);
        }
        for constant in &cls.consts {
            if !constant.is_case && constant.value.borrow().is_none() {
                self.evaluate_constant(cls, constant)?;
            }
        }
        let mut out = Vec::with_capacity(cls.props.len());
        for pi in &cls.props {
            let v = match &pi.default {
                None => None,
                // Most are literals of the declared type: nothing to
                // evaluate or convert, so no declaring class to look up.
                Some(ConstExpr::Value(lit))
                    if pi.ty.as_ref().is_none_or(|t| t.keeps_default(lit)) =>
                {
                    Some(lit.clone())
                }
                Some(e) => Some(self.evaluate_default(cls, pi, e)?),
            };
            out.push(Value::from_opt(v));
        }
        // `zend_update_class_constants` then evaluates the static property
        // initializers.
        for sp in &cls.static_props {
            if !sp.initialized.get() {
                self.init_static_prop(cls, sp)?;
            }
        }
        // php-src builds `default_properties_table` when it compiles the
        // class: the cached copy is not request memory the first `new`
        // allocates (cloning the values only shares them).
        let last = defaults_last(cls, &out);
        let copy = || php_memlimit::persistent(|| out.clone());
        let saved = if last {
            crate::kept_heap::with_its_owner(copy)
        } else {
            copy()
        };
        *cls.defaults.borrow_mut() = Some(saved);
        cls.sync_defaults_raw();
        cls.defaults_last.set(last);
        if !last {
            self.written.note_class(cls);
        }
        Ok(out)
    }

    /// [`Self::class_defaults`] of a class an earlier request evaluated, whose
    /// parent is done: what `update` lists, in the same order.
    #[inline(never)]
    fn class_defaults_again(
        &mut self,
        cls: &Rc<Class>,
        update: &crate::class::ClassUpdate,
    ) -> VmResult<Vec<Value>> {
        for &i in &update.consts {
            let constant = &cls.consts[i as usize];
            if constant.value.borrow().is_none() {
                self.evaluate_constant(cls, constant)?;
            }
        }
        let mut out = object::copy_slots(&update.values);
        for &i in &update.props {
            let pi = &cls.props[i as usize];
            if let Some(e) = &pi.default {
                out[i as usize] = self.evaluate_default(cls, pi, e)?;
            }
        }
        for &i in &update.statics {
            let sp = &cls.static_props[i as usize];
            if !sp.initialized.get() {
                self.init_static_prop(cls, sp)?;
            }
        }
        let saved = php_memlimit::persistent(|| out.clone());
        *cls.defaults.borrow_mut() = Some(saved);
        cls.sync_defaults_raw();
        self.written.note_class(cls);
        Ok(out)
    }

    /// Evaluates the constant `constant` of `cls` in its class's scope.
    fn evaluate_constant(
        &mut self,
        cls: &Rc<Class>,
        constant: &crate::class::ClassConst,
    ) -> VmResult<()> {
        let scope = if constant.class.eq_ignore_ascii_case(cls.name.as_bytes()) {
            cls.clone()
        } else {
            self.class_by_name(&constant.class)
                .unwrap_or_else(|| cls.clone())
        };
        crate::reflection::with_scope(self, Some(scope), |vm| {
            vm.update_class_constant(cls, &constant.name)
        })
    }

    /// The value of the default `e` of property `pi` of `cls`, of its type.
    fn evaluate_default(
        &mut self,
        cls: &Rc<Class>,
        pi: &Rc<PropInfo>,
        e: &ConstExpr,
    ) -> VmResult<Value> {
        let decl = if pi.class.eq_ignore_ascii_case(cls.name.as_bytes()) {
            cls.clone()
        } else {
            self.class_by_name(&pi.class).unwrap_or_else(|| cls.clone())
        };
        let v = self.eval_const_expr(e, Some(&decl))?;
        // ("property initializers must always be evaluated with strict
        // types", `update_property`.)
        self.coerce_prop_with(None, pi, v, true)
    }

    /// Gives the static property `sp` of `cls` its default, of its type
    /// (`update_property`); after an exception the next access tries again.
    pub(crate) fn init_static_prop(&mut self, cls: &Rc<Class>, sp: &StaticProp) -> VmResult<()> {
        if let Some(d) = &sp.default {
            let v = match d {
                // (Checked and converted by the compiler.)
                ConstExpr::Value(lit) => lit.clone(),
                ConstExpr::Code(_) | ConstExpr::Native(_) => {
                    let decl = if sp.class.eq_ignore_ascii_case(cls.name.as_bytes()) {
                        cls.clone()
                    } else {
                        self.class_by_name(&sp.class).unwrap_or_else(|| cls.clone())
                    };
                    let v = self.eval_const_expr(d, Some(&decl))?;
                    self.static_initializer_checked(sp, v)?
                }
            };
            self.written.note_static(sp, self.request_id);
            *sp.cell.borrow_mut() = v;
        } else {
            self.written.note_static(sp, self.request_id);
            *sp.cell.borrow_mut() = sp.without_default();
        }
        sp.initialized.set(true);
        Ok(())
    }

    /// The first access of a request to the static property `sp`, whose class
    /// has nothing to evaluate before: [`Self::init_static_prop`] when the
    /// default is a literal or none, which cannot fail; `false`, and nothing
    /// done, for any other.
    pub(crate) fn init_literal_static(&mut self, sp: &StaticProp) -> bool {
        let v = match &sp.default {
            None => sp.without_default(),
            Some(ConstExpr::Value(lit)) => lit.clone(),
            Some(ConstExpr::Code(_) | ConstExpr::Native(_)) => return false,
        };
        if sp.initialized.get() {
            return false;
        }
        self.written.note_static(sp, self.request_id);
        *sp.cell.borrow_mut() = v;
        sp.initialized.set(true);
        crate::typed_refs::note_static_prop(sp);
        true
    }

    /// `object_init_ex`: creates an instance without calling the constructor.
    #[inline]
    pub(crate) fn instantiate(&mut self, cls: &Rc<Class>) -> VmResult<Obj> {
        // `object_and_properties_init`: a single flag test on the common
        // path (`ce->ce_flags & (ZEND_ACC_INTERFACE|ZEND_ACC_TRAIT|...)`),
        // plus the "Generator" name (a length test for most names).
        if cls.flags & NOT_INSTANTIABLE == 0
            && (cls.lc_name.len() != 9 || cls.lc_name.as_bytes() != b"generator")
        {
            return self.instantiate_unchecked(cls);
        }
        self.instantiate_checked(cls)
    }

    /// [`Self::instantiate`] past its fast path: the instantiability errors
    /// in php-src's order.
    #[inline(never)]
    fn instantiate_checked(&mut self, cls: &Rc<Class>) -> VmResult<Obj> {
        if cls.is_interface() {
            std::hint::cold_path();
            return Err(self.make_throw(
                "Error",
                &format!("Cannot instantiate interface {}", cls.name),
            ));
        }
        if cls.is_trait() {
            std::hint::cold_path();
            return Err(self.make_throw("Error", &format!("Cannot instantiate trait {}", cls.name)));
        }
        if cls.is_enum() {
            std::hint::cold_path();
            return Err(self.make_throw("Error", &format!("Cannot instantiate enum {}", cls.name)));
        }
        if cls.flags & cflags::ABSTRACT != 0 {
            std::hint::cold_path();
            return Err(self.make_throw(
                "Error",
                &format!("Cannot instantiate abstract class {}", cls.name),
            ));
        }
        if cls.lc_name.as_bytes() == b"generator" || cls.flags & cflags::NO_NEW != 0 {
            // `object_init_ex` succeeds for these classes (they have a
            // `create_object`); it is their `get_constructor`
            // (`zend_generator_get_constructor`, `zend_closure_get_constructor`)
            // that throws, after `ZEND_NEW` created the object. So the
            // rejected object takes a handle, the Error object the next one,
            // and freeing the rejected object afterwards puts its handle at
            // the head of the free list (the next `new` reuses it).
            let rejected = object::new_object(cls.clone(), Vec::new());
            let err = if cls.lc_name.as_bytes() == b"generator" {
                self.make_throw(
                    "Error",
                    "The \"Generator\" class is reserved for internal use and cannot be manually instantiated",
                )
            } else {
                self.make_throw(
                    "Error",
                    &format!("Instantiation of class {} is not allowed", cls.name),
                )
            };
            object::discard_rejected(rejected);
            return Err(err);
        }
        self.instantiate_unchecked(cls)
    }

    /// Creates an instance without the instantiability checks.
    #[inline]
    pub(crate) fn instantiate_unchecked(&mut self, cls: &Rc<Class>) -> VmResult<Obj> {
        // `object_properties_init`: once the class's default properties are
        // evaluated (`ZEND_ACC_CONSTANTS_UPDATED`), they are copied straight
        // into the new object's inline slots. The `Ref` is released before
        // the slow path, which fills the cache.
        let (dptr, dlen, all_plain) = cls.defaults_raw();
        let o = if !dptr.is_null() {
            // SAFETY: `defaults_raw` mirrors `cls.defaults` which stays live for the request.
            let d = unsafe { std::slice::from_raw_parts(dptr, dlen) };
            object::new_object_from_defaults_fast(cls.clone(), d, all_plain)
        } else {
            let slots = self.class_defaults(cls)?;
            if cls.flags & cflags::NATIVE_STATE != 0 {
                // In a block with room for its native state, as every
                // later instance is.
                object::new_object_from_defaults(cls.clone(), &slots)
            } else {
                object::new_object(cls.clone(), slots)
            }
        };
        if cls.internal == InternalKind::Throwable {
            self.init_throwable(&o)?;
        }
        if let Some(hooks) = &cls.hooks {
            if let Some(f) = hooks.create {
                f(self, &o)?;
            }
        }
        Ok(o)
    }

    /// `(object)` cast of an array.
    pub(crate) fn array_to_object(&mut self, a: &ZArray) -> VmResult<Value> {
        let o = self.create_std_object_vm()?;
        if let Some(obj) = o.as_object() {
            // `convert_to_object`: the array itself when its keys are all
            // strings (`zend_symtable_to_proptable`).
            *object::data(obj).dynamic.borrow_mut() = Some(a.symtable_to_proptable());
        }
        Ok(o)
    }

    /// A new `stdClass` instance.
    pub(crate) fn create_std_object_vm(&mut self) -> VmResult<Value> {
        Ok(self.std_object())
    }

    /// [`create_std_object_vm`](Self::create_std_object_vm), which cannot
    /// fail.
    pub(crate) fn std_object(&self) -> Value {
        let cls = self
            .classes
            .get(&php_runtime::zstr!("stdclass"))
            .cloned()
            .expect("stdClass");
        Value::Object(object::new_object_from_defaults(cls, &[]))
    }

    /// The property table with mangled names (`var_dump`, `foreach`,
    /// `get_object_vars`): `zend_std_get_properties`, which materializes
    /// `zobj->properties` (see [`object::note_property_table`]).
    pub(crate) fn object_prop_table(
        &mut self,
        o: &Obj,
        include_uninit: bool,
    ) -> Vec<(ArrayKey, Option<Value>, Option<Rc<PropInfo>>)> {
        self.prop_table_entries(o, include_uninit, true)
    }

    /// The entries of [`Self::object_prop_table`] without materializing a
    /// property table (`zend_std_build_object_properties_array`, the
    /// `(array)` cast of an object without one).
    fn object_prop_entries(
        &mut self,
        o: &Obj,
        include_uninit: bool,
    ) -> Vec<(ArrayKey, Option<Value>, Option<Rc<PropInfo>>)> {
        self.prop_table_entries(o, include_uninit, false)
    }

    /// [`Vm::object_prop_table`]; with `build` false the listing does not
    /// count as building `zobj->properties`.
    fn prop_table_entries(
        &mut self,
        o: &Obj,
        include_uninit: bool,
        build: bool,
    ) -> Vec<(ArrayKey, Option<Value>, Option<Rc<PropInfo>>)> {
        if let Some(instance) = crate::reflection::lazy::proxy_instance(o) {
            return self.prop_table_entries(&instance, include_uninit, build);
        }
        let cls = object::class_of(o).clone();
        let d = object::data(o);
        if build {
            object::note_property_table(d);
        }
        // A table of frozen copies lists them, and has no entries for
        // properties that were undefined when it was copied.
        let stale = crate::lazy::stale_slots(d);
        let include_uninit = include_uninit && stale.is_none();
        let slots = d.slots.borrow();
        let mut out = Vec::with_capacity(cls.props.len());
        for pi in &cls.props {
            if pi.is_virtual() {
                continue;
            }
            let v = match &stale {
                Some(frozen) => frozen
                    .get(pi.slot as usize)
                    .cloned()
                    .and_then(Value::into_opt),
                None => slots
                    .get(pi.slot as usize)
                    .cloned()
                    .and_then(Value::into_opt),
            };
            if v.is_none() && !(include_uninit && pi.ty.is_some()) {
                continue;
            }
            let key = mangle(pi);
            out.push((key, v, Some(pi.clone())));
        }
        drop(slots);
        if let Some(t) = d.dynamic.borrow().as_ref() {
            for (k, v) in t.iter() {
                out.push((k.clone(), Some(v.clone()), None));
            }
        }
        if let Some(order) = object::prop_order(d) {
            order.sort(&mut out, |(k, _, pi)| (pi.as_ref().map(|p| p.slot), k));
        }
        out
    }

    /// `get_mangled_object_vars()` of an object whose class declares no
    /// property: with the standard handlers, the object's own table,
    /// shared (`zend_proptable_to_symtable`), built empty when it has none;
    /// with others, a copy of plain dynamic properties (no reference, no
    /// numeric-string name). `None` (nothing changed) for any other object.
    pub(crate) fn mangled_vars_dynamic_only(&mut self, o: &Obj) -> Option<ZArray> {
        let d = object::data(o);
        if !d.class.props.is_empty()
            || d.flags.get() & (oflags::PROP_ORDER | oflags::STALE_PROPS) != 0
            || !d.not_lazy()
        {
            std::hint::cold_path();
            return None;
        }
        if d.class.hooks.is_none() && !d.has_side_state() {
            return object::shared_property_table(d, true);
        }
        let arr = match d.dynamic.borrow().as_ref() {
            None => ZArray::init(),
            Some(t)
                if t.iter().all(|(k, v)| {
                    !v.ty_in(php_runtime::tymask::REFERENCE)
                        && !matches!(k.kind(), KeyRef::Str(s)
                            if php_runtime::numeric::handle_numeric_str(s.as_bytes()).is_some())
                }) =>
            {
                ZArray::from_table((**t).clone())
            }
            Some(_) => {
                std::hint::cold_path();
                return None;
            }
        };
        Some(arr)
    }

    /// `(array)` of an object with declared properties and the standard
    /// handlers, its properties in the usual order
    /// (`zend_std_build_object_properties_array`, and the dynamic ones
    /// after them). `None`, with nothing changed, for any other object.
    fn plain_object_to_array(o: &Obj) -> Option<ZArray> {
        let d = object::data(o);
        if d.class.props.is_empty()
            || d.class.hooks.is_some()
            || d.has_side_state()
            || !d.not_lazy()
            || d.flags.get() & (oflags::PROP_ORDER | oflags::STALE_PROPS) != 0
        {
            return None;
        }
        // A reference only the property holds is unwrapped.
        let copy = |v: &Value| match v.kind() {
            Kind::Reference(r) if r.refcount() == 1 => r.get(),
            _ => v.clone(),
        };
        let slots = d.slots.borrow();
        let dynamic = d.dynamic.borrow();
        let more = dynamic.as_ref().map_or(0, |t| t.len());
        let mut t = HashTable::with_capacity_mixed(d.class.props.len() + more);
        // What the private names of one class start with, made once.
        let mut start: Vec<u8> = Vec::new();
        let mut of: Option<&ZStr> = None;
        for pi in &d.class.props {
            if pi.is_virtual() {
                continue;
            }
            if let Some(v) = slots.get(pi.slot as usize).and_then(Value::as_opt) {
                let name = if pi.visibility() == flags::PRIVATE {
                    if of != Some(&pi.class) {
                        start.clear();
                        start.push(0);
                        start.extend_from_slice(pi.class.as_bytes());
                        start.push(0);
                        of = Some(&pi.class);
                    }
                    ZStr::concat(&start, pi.name.as_bytes())
                } else {
                    mangled_name(pi)
                };
                // (No two declared properties have the same mangled name.)
                t.add_new_str(name, copy(v));
            }
        }
        if let Some(dynamic) = dynamic.as_ref() {
            for (k, v) in dynamic.iter() {
                let k = match k.kind() {
                    KeyRef::Str(s) => ArrayKey::from_zstr(s),
                    KeyRef::Int(i) => ArrayKey::Int(*i),
                };
                t.insert(k, copy(v));
            }
        }
        Some(ZArray::from_table(t))
    }

    /// `(array) $obj`.
    pub(crate) fn object_to_array(&mut self, o: &Obj) -> VmResult<ZArray> {
        if let Some(a) = Self::plain_object_to_array(o) {
            return Ok(a);
        }
        if let Some(instance) = crate::reflection::lazy::proxy_instance(o) {
            return self.object_to_array(&instance);
        }
        // `convert_to_array`: a Closure becomes `[closure]`.
        if object::class_of(o).lc_name.as_bytes() == b"closure" {
            return Ok(ZArray::from_values([Value::Object(o.clone())]));
        }
        // Native `get_properties_for(ZEND_PROP_PURPOSE_ARRAY_CAST)`.
        let hook = object::class_of(o)
            .hooks
            .as_ref()
            .and_then(|h| h.properties_for);
        if let Some(f) = hook {
            if let Some(t) = f(self, o, php_runtime::PropertyPurpose::ArrayCast)? {
                return Ok(t);
            }
        }
        // `zend_get_properties_no_lazy_init`: no initialization here.
        if let Some(a) = self.internal_object_array(o)? {
            return Ok(a);
        }
        // An object with a properties table, of a class without declared
        // properties and with the standard handlers: the table itself,
        // shared (`zend_proptable_to_symtable`). Without a table, a new
        // array (`zend_std_build_object_properties_array`).
        let d = object::data(o);
        if d.class.props.is_empty()
            && d.class.hooks.is_none()
            && !d.has_side_state()
            && d.not_lazy()
            && d.flags.get() & (oflags::PROP_ORDER | oflags::STALE_PROPS) == 0
        {
            if let Some(t) = object::shared_property_table(d, false) {
                return Ok(t);
            }
        }
        let entries = self.object_prop_entries(o, false);
        // A reference only the property holds is unwrapped
        // (`zend_std_build_object_properties_array`, `zend_array_dup`, the
        // conversion of `zend_proptable_to_symtable`), except when a plain
        // dynamic property table is shared as is (GH-8655).
        let has_dynamic = object::data(o)
            .dynamic
            .borrow()
            .as_ref()
            .is_some_and(|t| !t.is_empty());
        let numeric = entries.iter().any(
            |(k, _, _)| matches!(k.kind(), KeyRef::Str(s) if matches!(ArrayKey::from_zstr(s).into_owned(), KeyOwned::Int(_))),
        );
        let unref = !object::class_of(o).props.is_empty() || !has_dynamic || numeric;
        let mut t = HashTable::new();
        for (k, v, _) in entries {
            let Some(v) = v else { continue };
            let k = match k.into_owned() {
                KeyOwned::Str(s) => ArrayKey::from_zstr(&s),
                KeyOwned::Int(i) => ArrayKey::Int(i),
            };
            let v = match v.into_owned() {
                // The property's handle plus this snapshot's.
                Owned::Reference(r) if unref && r.refcount() <= 2 => r.get(),
                v => Value::from(v),
            };
            t.insert(k, v);
        }
        Ok(ZArray::from_table(t))
    }

    /// Clones an object (`clone $o`).
    pub(crate) fn clone_value(&mut self, v: Value) -> VmResult<Value> {
        let o = match v.into_owned() {
            Owned::Object(o) => o,
            Owned::Reference(r) => return self.clone_value(r.get()),
            other => {
                let other = Value::from(other);
                // `ZEND_CLONE`, kept in sync with the `clone()` function.
                return Err(self.make_throw(
                    "TypeError",
                    &format!(
                        "clone(): Argument #1 ($object) must be of type object, {} given",
                        other.value_name()
                    ),
                ));
            }
        };
        if let Some(n) = self.clone_plain(&o) {
            return Ok(Value::Object(n));
        }
        self.clone_with_code(o)
    }

    /// [`Self::clone_value`] of an object that [`Self::clone_plain`] left.
    pub(crate) fn clone_with_code(&mut self, o: Obj) -> VmResult<Value> {
        // Lazy objects initialize first; proxies clone the real instance.
        if let Some(v) = crate::reflection::lazy::clone_lazy(self, &o)? {
            return Ok(v);
        }
        let cls = object::class_of(&o).clone();
        if cls.is_enum() {
            std::hint::cold_path();
            return Err(self.make_throw(
                "Error",
                &format!(
                    "Trying to clone an uncloneable object of class {}",
                    cls.name
                ),
            ));
        }
        if cls.flags & cflags::NO_CLONE != 0 {
            std::hint::cold_path();
            return Err(self.make_throw(
                "Error",
                &format!(
                    "Trying to clone an uncloneable object of class {}",
                    object::display_name(&cls.name)
                ),
            ));
        }
        if let Some(m) = &cls.magic.clone {
            let scope = self.scope();
            if !self.can_access_method(m, scope.as_ref()) {
                let vis = if m.visibility() == flags::PRIVATE {
                    "private"
                } else {
                    "protected"
                };
                return Err(self.make_throw(
                    "Error",
                    &format!(
                        "Call to {vis} method {}::{}() from {}",
                        m.scope().name.to_string_lossy(),
                        m.name,
                        scope_display(scope.as_ref())
                    ),
                ));
            }
        }
        let (n, cloned) = self.clone_members(&o);
        cloned.map(|()| Value::Object(n))
    }

    /// The class's `clone_obj` handler: a copy of `o` on which `__clone()`
    /// was called, with none of [`Vm::clone_value`]'s checks (an internal
    /// function that clones, as `date_clone_immutable()`, makes none). The
    /// copy comes back beside what `__clone()` threw, as in C, where the
    /// caller goes on with it.
    pub fn clone_members(&mut self, o: &Obj) -> (Obj, VmResult<()>) {
        let cls = object::class_of(o).clone();
        let d = object::data(o);
        // A reference kept in a slot (shared with another holder) makes the
        // clone a type source of it, registered below; without one there
        // is nothing to register (`add_object_type_sources` walks every
        // slot).
        let mut kept_ref = false;
        let n = {
            let src = d.slots.borrow();
            if src
                .iter()
                .any(|s| matches!(s.as_opt().map(Value::kind), Some(Kind::Reference(_))))
            {
                let slots: Vec<Value> = src
                    .iter()
                    .map(|s| {
                        Value::from_opt(s.as_opt().map(|v| match v.kind() {
                            Kind::Reference(r) if r.refcount() == 1 => r.get(),
                            _ => {
                                kept_ref |= v.ty_in(php_runtime::tymask::REFERENCE);
                                v.clone()
                            }
                        }))
                    })
                    .collect();
                drop(src);
                object::new_object(cls.clone(), slots)
            } else {
                // No reference among the slots (the common case): copied
                // into the new object as `new` copies a class's defaults,
                // without a vector in between (`zend_objects_clone_members`'
                // copy of the properties table).
                object::new_object_from_defaults(cls.clone(), &src)
            }
        };
        if kept_ref {
            self.add_object_type_sources(&n);
        }
        let nd = object::data(&n);
        nd.copy_unset_flags(d);
        *nd.dynamic.borrow_mut() = object::clone_dynamic(d);
        object::copy_prop_order(d, nd);
        crate::lazy::copy_stale_slots(d, nd);
        self.clone_internal(o, &n);
        let hooks = cls.hooks.as_ref();
        if let Some(f) = hooks.and_then(|h| h.clone) {
            if let Err(e) = f(self, o, &n) {
                return (n, Err(e));
            }
        }
        let after = hooks.and_then(|h| h.clone_after);
        if after.is_some() {
            if let Some(f) = hooks.and_then(|h| h.create) {
                if let Err(e) = f(self, &n) {
                    return (n, Err(e));
                }
            }
        }
        // Markers left by an earlier object with the same handle (or by a
        // clone-with) must not leak into this clone.
        self.clear_reinit(&n);
        let called = match cls.magic.clone.clone() {
            Some(m) => self
                .with_reinitable_props(&n, |vm| vm.call_method(&n, &m, Vec::new()))
                .map(drop),
            None => Ok(()),
        };
        if let Some(f) = after {
            f(o, &n);
        }
        (n, called)
    }

    /// `clone` of an object that needs none of [`Vm::clone_value`]'s
    /// special cases: a class without `__clone`, clone hook or enum/uncloneable
    /// flag, an instance with no lazy or internal state, no reordered
    /// properties, no materialized property table and no reference in a
    /// slot (dynamic properties are copied). `None` when any applies;
    /// nothing was changed.
    pub(crate) fn clone_plain(&mut self, o: &Obj) -> Option<Obj> {
        let n = clone_plain_raw(o)?;
        self.clear_reinit(&n);
        Some(n)
    }

    /// Runs `f` with the readonly properties of `o` reinitializable once
    /// each (`zend_object_set_properties_reinitable(o, true)` … `false`), as
    /// around `__clone()` and `__unserialize()`.
    pub(crate) fn with_reinitable_props<T>(
        &mut self,
        o: &Obj,
        f: impl FnOnce(&mut Vm) -> VmResult<T>,
    ) -> VmResult<T> {
        let d = object::data(o);
        let was = d.flags.get() & oflags::CLONING;
        self.clear_reinit(o);
        d.flags.set(d.flags.get() | oflags::CLONING);
        let r = f(self);
        d.flags.set((d.flags.get() & !oflags::CLONING) | was);
        self.clear_reinit(o);
        r
    }
}

/// [`Vm::clone_plain`] without the reinitialization markers of the clone
/// (`Vm::clear_reinit`): the markers belong to readonly properties, so for
/// a class with none ([`has_readonly_prop`]) there is nothing to forget and
/// the clone needs no VM.
pub(crate) fn clone_plain_raw(o: &Obj) -> Option<Obj> {
    let d = object::data(o);
    let cls = &d.class;
    if cls.flags & (cflags::ENUM | cflags::NO_CLONE) != 0
        || cls.magic.clone.is_some()
        || cls
            .hooks
            .as_ref()
            .is_some_and(|h| h.clone.is_some() || h.clone_after.is_some())
        || d.flags.get()
            & (oflags::PROP_ORDER
                | oflags::PROPS_TABLE
                | oflags::STALE_PROPS
                | oflags::INLINE_NATIVE)
            != 0
        || !d.not_lazy()
        || d.has_boxed_internal()
    {
        return None;
    }
    let n = {
        let src = d.slots.borrow();
        if src
            .iter()
            .any(|s| matches!(s.as_opt().map(Value::kind), Some(Kind::Reference(_))))
        {
            return None;
        }
        object::new_object_from_defaults(cls.clone(), &src)
    };
    let nd = object::data(&n);
    nd.copy_unset_flags(d);
    // The dynamic properties are copied as the general path does.
    *nd.dynamic.borrow_mut() = object::clone_dynamic(d);
    Some(n)
}

/// The mangled property-table key of a declared property.
pub(crate) fn mangle(pi: &PropInfo) -> ArrayKey {
    ArrayKey::Str(mangled_name(pi))
}

/// [`mangle`]'s name.
fn mangled_name(pi: &PropInfo) -> ZStr {
    match pi.visibility() {
        flags::PRIVATE => ZStr::concat_all(&[
            &b"\0"[..],
            pi.class.as_bytes(),
            &b"\0"[..],
            pi.name.as_bytes(),
        ]),
        flags::PROTECTED => ZStr::concat(b"\0*\0", pi.name.as_bytes()),
        _ => pi.name.clone(),
    }
}

/// The property name of a parent hook trampoline (`$prop::get`).
fn trampoline_prop(a: &crate::func::Args) -> ZStr {
    let Some(f) = &a.func else {
        return ZStr::from("");
    };
    let n = f.name.as_bytes();
    let n = n.strip_prefix(b"$").unwrap_or(n);
    let n = n
        .strip_suffix(b"::get")
        .or_else(|| n.strip_suffix(b"::set"))
        .unwrap_or(n);
    ZStr::from(n.to_vec())
}

fn parent_backing_get(vm: &mut Vm, a: &mut crate::func::Args) -> VmResult<Value> {
    let o = a.this_obj();
    let name = trampoline_prop(a);
    let cls = object::class_of(&o).clone();
    if let Some(pi) = cls.prop_map.get(&name).cloned() {
        if pi.is_virtual() {
            std::hint::cold_path();
            return Err(vm.virtual_error(&o, &pi, "Must not read from virtual property"));
        }
        let o = vm.lazy_object_for_slot(&o, pi.slot as usize)?;
        let v = object::data(&o).slots.borrow()[pi.slot as usize].clone();
        return match v.into_opt() {
            Some(v) => Ok(v.deref()),
            // `read_property` from the trampoline: an unset backing slot
            // falls back to `__get()`, whose result must fit the type.
            None if !object::data(&o).slot_uninit(pi.slot as usize, pi.ty.is_some())
                && vm.has_read_magic(&o, &name, FetchMode::Read) =>
            {
                let mut v = vm.magic_read(&o, &name, FetchMode::Read)?;
                vm.verify_magic_get_result(&pi, &mut v)?;
                Ok(v)
            }
            None => Err(vm.make_throw(
                "Error",
                &format!(
                    "Typed property {}::${} must not be accessed before initialization",
                    pi.class, pi.name
                ),
            )),
        };
    }
    Ok(Value::Null)
}

fn parent_backing_set(vm: &mut Vm, a: &mut crate::func::Args) -> VmResult<Value> {
    let o = a.this_obj();
    let name = trampoline_prop(a);
    let v = a.at(0);
    let cls = object::class_of(&o).clone();
    if let Some(pi) = cls.prop_map.get(&name).cloned() {
        if pi.is_virtual() {
            std::hint::cold_path();
            return Err(vm.virtual_error(&o, &pi, "Must not write to virtual property"));
        }
        let o = vm.lazy_object_for_slot(&o, pi.slot as usize)?;
        let v = vm.coerce_prop(Some(&o), &pi, v)?;
        let old = {
            let d = object::data(&o);
            let mut slots = d.slots.borrow_mut();
            let slot = &mut slots[pi.slot as usize];
            if let Some(r) = slot.as_php_ref() {
                Some(r.replace(v.clone()))
            } else {
                slot.replace(v.clone())
            }
        };
        drop(old);
        return Ok(v);
    }
    Ok(Value::Null)
}

impl Vm {
    /// `ZEND_INIT_PARENT_PROPERTY_HOOK_CALL`: the call `parent::$prop::get()`
    /// or `::set()` makes in a hook running on `this`: the parent class's
    /// hook, or its backing value's read or write when it has none
    /// (`zend_get_property_hook_trampoline`).
    pub(crate) fn parent_hook_call(
        &mut self,
        prop: ZStr,
        set: bool,
        this: Option<Obj>,
        called: Option<Rc<crate::class::Class>>,
    ) -> VmResult<crate::vm::PendingCall> {
        let scope = self.scope();
        let Some(parent) = scope.as_ref().and_then(|s| s.parent.clone()) else {
            std::hint::cold_path();
            return Err(self.make_throw(
                "Error",
                "Cannot use \"parent\" when current class scope has no parent",
            ));
        };
        let Some(pi) = parent.prop_map.get(&prop).cloned() else {
            std::hint::cold_path();
            return Err(self.make_throw(
                "Error",
                &format!(
                    "Undefined property {}::${}",
                    object::display_name(&parent.name),
                    prop
                ),
            ));
        };
        if pi.visibility() == flags::PRIVATE {
            std::hint::cold_path();
            return Err(self.make_throw(
                "Error",
                &format!(
                    "Cannot access private property {}::${}",
                    object::display_name(&parent.name),
                    prop
                ),
            ));
        }
        let hook = pi
            .hooks
            .as_ref()
            .and_then(|h| if set { h.set.clone() } else { h.get.clone() });
        let call = if let Some(f) = hook {
            let decl = self.class_by_name(f.class_name.as_ref().unwrap_or(&pi.class));
            crate::vm::PendingCall {
                this,
                scope: decl,
                called,
                ..crate::vm::PendingCall::new(crate::func::Func::User(f))
            }
        } else {
            let sig = if set {
                "set(mixed $value): mixed"
            } else {
                "get(): mixed"
            };
            let s = crate::builtins::sig::parse_sig_borrowed(sig);
            let b = crate::func::Builtin::new(
                ZStr::from_message(&format!("${prop}::{}", if set { "set" } else { "get" })),
                crate::func::Signature {
                    params: s.params,
                    defaults: s.defaults,
                    required: s.required,
                    return_type: None,
                },
                0,
                if set {
                    parent_backing_set
                } else {
                    parent_backing_get
                },
            );
            // `zend_get_property_hook_trampoline`: scoped to the
            // declaring class of the parent property.
            let decl = self.class_by_name(&pi.class).unwrap_or(parent);
            crate::vm::PendingCall {
                this,
                scope: Some(decl),
                ..crate::vm::PendingCall::new(crate::func::Func::Builtin(Rc::new(b)))
            }
        };
        Ok(call)
    }
}

/// [`Vm::prop_proto_class`] of a property `cls` has: its declaring class
/// is `cls` or one of its parents, found along the chain by name (the
/// lookup in the class table cost ~250 instructions on each access to a
/// protected property from outside its class), then the topmost
/// non-private declaration above it. `None` when the chain does not hold
/// the declaring class.
fn prop_proto_in<'c>(cls: &'c Class, pi: &PropInfo) -> Option<&'c Class> {
    let mut c = cls;
    while !same_class_name(&c.name, &pi.class) {
        c = c.parent.as_deref()?;
    }
    while let Some(p) = c.parent.as_deref() {
        if p.prop_map
            .get(&pi.name)
            .is_some_and(|x| x.visibility() != flags::PRIVATE && x.flags & flags::STATIC == 0)
        {
            c = p;
        } else {
            break;
        }
    }
    Some(c)
}
