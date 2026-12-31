// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Enums (`Zend/zend_enum.c`), internal object hooks and callable checks.

use crate::class::{Class, ClassConst};
use crate::object;
use crate::types::mask;
use crate::vm::{Vm, VmResult};
use php_runtime::{ArrayKey, Obj, Value, ZArray, ZStr};
use php_runtime::{Kind, Owned};
use std::cell::RefCell;
use std::rc::Rc;

mod callable;
#[cfg(test)]
mod tests;

/// The slot of a case's `$value` (`zend_enum_fetch_case_value()`): `$name`
/// is the first property of every enum, `$value` the second.
const VALUE_SLOT: usize = 1;

thread_local! {
    /// Backed enums whose case table is being built (guards against
    /// re-entrance from case value expressions).
    static BUILDING: RefCell<Vec<*const Class>> = const { RefCell::new(Vec::new()) };
}

impl Vm {
    /// [`Self::enum_case_alone`] by name.
    pub(crate) fn enum_case_by_name(&mut self, cls: &Rc<Class>, name: &ZStr) -> VmResult<Value> {
        let Some(c) = cls.find_const(&name).cloned() else {
            return Err(self.make_throw(
                "Error",
                &format!(
                    "Undefined constant {}::{}",
                    crate::errors::diag(cls.name.as_bytes()),
                    crate::errors::diag(name.as_bytes())
                ),
            ));
        };
        if !c.is_case {
            return Err(self.make_throw(
                "Error",
                &format!("{}::{} is not a case", cls.name, name.to_string_lossy()),
            ));
        }
        self.enum_case_alone(cls, &c)
    }

    /// The object of enum case `c`, made now if it isn't yet
    /// (`zval_update_constant_ex()`): the other cases are not made, and the
    /// type of its value is not checked, as [`Self::enum_ensure_backed_table`]
    /// does. Like the class constant zval of php-src, the case constant's
    /// value is the only owner of the object (so
    /// `debug_zval_dump(Foo::Bar)` shows refcount 2).
    pub(crate) fn enum_case_alone(
        &mut self,
        cls: &Rc<Class>,
        c: &Rc<ClassConst>,
    ) -> VmResult<Value> {
        if let Some(v) = c.value.borrow().as_ref() {
            return Ok(v.clone());
        }
        let value = match cls.backing {
            Some(_) => Some(self.eval_const_expr(&c.expr, Some(cls))?),
            None => None,
        };
        Ok(self.enum_create_case(cls, c, value))
    }

    /// The backing value of case `c`, evaluated unless the case has its
    /// object, and type-checked.
    fn enum_case_backing_value(&mut self, cls: &Rc<Class>, c: &ClassConst) -> VmResult<Value> {
        let made = c.value.borrow().clone();
        let v = match made.as_ref().and_then(Value::as_object) {
            Some(o) => Self::enum_case_value(o).unwrap_or_default(),
            None => self.eval_const_expr(&c.expr, Some(cls))?,
        };
        let is_int = cls.backing == Some(mask::LONG);
        let ok = if is_int {
            v.ty_in(php_runtime::tymask::LONG)
        } else {
            v.ty_in(php_runtime::tymask::STRING)
        };
        if !ok {
            let ty = if is_int { "int" } else { "string" };
            return Err(self.make_throw(
                "TypeError",
                &format!(
                    "Enum case type {} does not match enum backing type {ty}",
                    crate::typecheck::given_type(&v)
                ),
            ));
        }
        Ok(v)
    }

    /// `zend_update_class_constants()` of a user's backed enum, for
    /// `ZEND_FETCH_CLASS_CONSTANT` and `from()`/`tryFrom()`: checks the
    /// backing values and makes the cases once a request (unless that is
    /// under way further up the stack). Cases made one by one before
    /// ([`Self::enum_case_alone`]) were not checked.
    pub(crate) fn enum_ensure_backed_table(&mut self, cls: &Rc<Class>) -> VmResult<()> {
        let ptr = Rc::as_ptr(cls);
        if cls.has_cases_of(self.cache_epoch) || BUILDING.with(|b| b.borrow().contains(&ptr)) {
            return Ok(());
        }
        BUILDING.with(|b| b.borrow_mut().push(ptr));
        let r = self.enum_build_backed_table(cls);
        BUILDING.with(|b| b.borrow_mut().retain(|p| !std::ptr::eq(*p, ptr)));
        if r.is_ok() {
            cls.extra_mut().cases_at.set(self.cache_epoch);
        }
        r
    }

    /// `zend_enum_build_backed_enum_table`: evaluates every case value,
    /// rejecting mismatched types and duplicates, then creates the cases.
    fn enum_build_backed_table(&mut self, cls: &Rc<Class>) -> VmResult<()> {
        let cases: Vec<Rc<ClassConst>> = cls.consts.iter().filter(|c| c.is_case).cloned().collect();
        let mut values: Vec<Value> = Vec::with_capacity(cases.len());
        // The backing values seen, and which case has each.
        let mut seen = php_runtime::array::HashTable::with_capacity(cases.len());
        for (i, c) in cases.iter().enumerate() {
            let v = self.enum_case_backing_value(cls, c)?;
            #[allow(clippy::cast_possible_wrap)] // a number of cases
            let at = Value::Int(i as i64);
            let first = match v.kind() {
                Kind::Int(k) => seen.insert_int(*k, at),
                Kind::Str(s) => seen.insert_str_raw_ref(s, at),
                _ => None,
            };
            if let Some(first) = first.and_then(|f| f.as_int()) {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let first = &cases[first as usize];
                return Err(self.make_throw(
                    "Error",
                    &format!(
                        "Duplicate value in enum {} for cases {} and {}",
                        cls.name, first.name, c.name
                    ),
                ));
            }
            values.push(v);
        }
        for (c, v) in cases.iter().zip(values) {
            if c.value.borrow().is_none() {
                self.enum_create_case(cls, c, Some(v));
            }
        }
        Ok(())
    }

    /// Creates (and caches) the object of case `c`.
    fn enum_create_case(&self, cls: &Rc<Class>, c: &Rc<ClassConst>, value: Option<Value>) -> Value {
        debug_assert!(cls.props[0].name.as_bytes() == b"name");
        let mut slots = Vec::with_capacity(cls.props.len());
        // The case name is the (interned) constant name.
        slots.push(Value::Str(c.name.interned()));
        slots.extend(value);
        slots.resize(cls.props.len(), Value::UNDEF);
        let o = object::new_object(cls.clone(), slots);
        let d = object::data(&o);
        d.flags.set(
            d.flags.get()
                | object::oflags::ENUM_CASE
                | object::oflags::NOT_COLLECTABLE
                | object::oflags::DESTRUCTED,
        );
        let v = Value::Object(o);
        *c.value.borrow_mut() = Some(v.clone());
        self.written.note_const(c);
        v
    }

    /// The backing value of an enum case object.
    pub(crate) fn enum_case_value(o: &Obj) -> Option<Value> {
        object::data(o)
            .slots
            .borrow()
            .get(VALUE_SLOT)
            .cloned()
            .and_then(Value::into_opt)
    }

    /// `zend_verify_enum`: link-time checks of an enum declaration
    /// (properties, forbidden magic methods, `Serializable`). Returns the
    /// compile error message.
    #[allow(clippy::unused_self)] // called as a link-time hook on the VM
    pub(crate) fn verify_enum(&self, cls: &Rc<Class>) -> Option<String> {
        let backed = cls.backing.is_some();
        let has_prop = cls
            .props
            .iter()
            .map(|p| &p.name)
            .chain(cls.static_props.iter().map(|p| &p.name))
            .any(|n| !(n.as_bytes() == b"name" || (backed && n.as_bytes() == b"value")));
        if has_prop {
            return Some(format!("Enum {} cannot include properties", cls.name));
        }
        let m = &cls.magic;
        let magic = [
            (m.construct.is_some(), "__construct"),
            (m.destruct.is_some(), "__destruct"),
            (m.clone.is_some(), "__clone"),
            (m.get.is_some(), "__get"),
            (m.set.is_some(), "__set"),
            (m.unset.is_some(), "__unset"),
            (m.isset.is_some(), "__isset"),
            (m.to_string.is_some(), "__toString"),
            (m.serialize.is_some(), "__serialize"),
            (m.unserialize.is_some(), "__unserialize"),
            (cls.methods.contains_key(&ZStr::from("__sleep")), "__sleep"),
            (
                cls.methods.contains_key(&ZStr::from("__wakeup")),
                "__wakeup",
            ),
            (
                cls.methods.contains_key(&ZStr::from("__set_state")),
                "__set_state",
            ),
        ];
        if let Some((_, name)) = magic.iter().find(|(has, _)| *has) {
            return Some(format!(
                "Enum {} cannot include magic method {name}",
                cls.name
            ));
        }
        if cls
            .interfaces
            .iter()
            .any(|i| i.lc_name.as_bytes() == b"serializable")
        {
            return Some(format!(
                "Enum {} cannot implement the Serializable interface",
                cls.name
            ));
        }
        None
    }

    /// The case name of an enum object.
    #[allow(clippy::unused_self)] // method-style API used across the VM
    pub(crate) fn enum_case_name(&self, o: &Obj) -> Option<ZStr> {
        let cls = object::class_of(o);
        let pi = cls.prop_map.get(&ZStr::from("name"))?;
        match object::data(o)
            .slots
            .borrow()
            .get(pi.slot as usize)
            .and_then(Value::as_opt)
            .map(Value::kind)
        {
            Some(Kind::Str(s)) => Some(s.clone()),
            _ => None,
        }
    }

    /// `Enum::cases()`.
    pub(crate) fn enum_cases_array(&mut self, cls: &Rc<Class>) -> VmResult<Value> {
        let mut out = Vec::new();
        for c in cls.consts.iter().filter(|c| c.is_case) {
            out.push(self.enum_case_alone(cls, c)?);
        }
        Ok(Value::Array(ZArray::from_values(out)))
    }

    /// `Enum::from()` / `Enum::tryFrom()` (`zend_enum_from_base`).
    pub(crate) fn enum_from(&mut self, cls: &Rc<Class>, v: Value, try_: bool) -> VmResult<Value> {
        let v = self.enum_from_key(cls, &v, try_)?;
        self.enum_ensure_backed_table(cls)?;
        // The cases' objects are compared as they are, without evaluating
        // or looking anything up by name.
        let found = match Self::enum_find_made_case(cls, &v) {
            Some(found) => found,
            None => {
                let mut found = None;
                for c in cls.consts.iter().filter(|c| c.is_case) {
                    let case = self.enum_case_alone(cls, c)?;
                    if let Some(o) = case.as_object() {
                        if Self::enum_case_value(o).is_some_and(|cv| backing_eq(&cv, &v)) {
                            found = Some(case);
                            break;
                        }
                    }
                }
                found
            }
        };
        if let Some(case) = found {
            return Ok(case);
        }
        if try_ {
            return Ok(Value::Null);
        }
        let desc = match v.kind() {
            Kind::Int(i) => i.to_string(),
            Kind::Str(s) => format!("\"{}\"", s.to_string_lossy()),
            _ => format!("{v:?}"),
        };
        Err(self.make_throw(
            "ValueError",
            &format!("{desc} is not a valid backing value for enum {}", cls.name),
        ))
    }

    /// The case of `cls` whose backing value is `v`, when every case of
    /// the enum has its object already: `Some(None)` for a value no case
    /// has, `None` while a case is still to be made (its value expression
    /// not evaluated yet, which may fail).
    fn enum_find_made_case(cls: &Rc<Class>, v: &Value) -> Option<Option<Value>> {
        let mut found = None;
        for c in cls.consts.iter().filter(|c| c.is_case) {
            let made = c.value.borrow();
            let o = made.as_ref()?.as_object()?;
            if found.is_none()
                && object::data(o)
                    .slots
                    .borrow()
                    .get(VALUE_SLOT)
                    .is_some_and(|cv| backing_eq(cv, v))
            {
                found = made.clone();
            }
        }
        Some(found)
    }

    /// The argument parsing of `zend_enum_from_base`: `Z_PARAM_LONG` for
    /// an int-backed enum; `Z_PARAM_STR` under `strict_types`, otherwise
    /// `Z_PARAM_STR_OR_LONG`, for a string-backed one (an int key is then
    /// converted to a string). The parameter is `@unchecked`: the declared
    /// `int|string` is arginfo only, so the value arrives as passed.
    fn enum_from_key(&mut self, cls: &Rc<Class>, v: &Value, try_: bool) -> VmResult<Value> {
        let is_int = cls.backing == Some(mask::LONG);
        let strict = self.builtin_caller_strict();
        let fname = if try_ { "tryFrom" } else { "from" };
        let key = match v.kind() {
            Kind::Int(_) if is_int || !strict => Some(v.clone()),
            Kind::Str(_) if !is_int => Some(v.clone()),
            _ if strict => None,
            Kind::Undef | Kind::Null => {
                // `zend_null_arg_deprecated` names the arginfo type.
                self.deprecated(&format!(
                    "{}::{fname}(): Passing null to parameter #1 ($value) of type string|int is deprecated",
                    cls.name
                ))?;
                Some(Value::Int(0))
            }
            _ => match self.parse_arg_long_weak(v)? {
                Some(l) => Some(Value::Int(l)),
                None if is_int => None,
                // `zend_parse_arg_str_or_long_slow`: then as a string.
                None => {
                    let mut s = v.clone();
                    if self.weak_scalar_coerce(mask::STRING, &mut s)? {
                        Some(s)
                    } else {
                        None
                    }
                }
            },
        };
        let Some(key) = key else {
            let expected = if is_int {
                "int"
            } else if strict {
                "string"
            } else {
                "string|int"
            };
            return Err(self.make_throw(
                "TypeError",
                &format!(
                    "{}::{fname}(): Argument #1 ($value) must be of type {expected}, {} given",
                    cls.name,
                    crate::typecheck::given_type(v)
                ),
            ));
        };
        Ok(match key.into_owned() {
            Owned::Int(i) if !is_int => Value::Str(php_runtime::convert::long_to_zstr(i)),
            k => Value::from(k),
        })
    }

    /// `ZEND_ARG_USES_STRICT_TYPES()`: whether the caller of the running
    /// builtin (the frame below its own) is user code declared with
    /// `strict_types=1`; an internal caller passes its arguments weakly.
    fn builtin_caller_strict(&self) -> bool {
        self.zend_arg_uses_strict_types()
    }

    /// Custom property table of internal objects (closures).
    #[allow(clippy::unnecessary_wraps)] // fallible hook signature used by the object handlers
    pub(crate) fn internal_object_array(&mut self, o: &Obj) -> VmResult<Option<ZArray>> {
        if self.closure_data(o).is_some() {
            return Ok(crate::closure::closure_debug_array(self, o));
        }
        Ok(None)
    }

    /// Whether an object has a custom property table.
    #[allow(clippy::unused_self)] // method-style API used by the object handlers
    pub(crate) fn has_internal_array(&self, o: &Obj) -> bool {
        object::has_internal::<crate::closure::ClosureData>(o)
    }

    /// Comparison of internal objects (`None`: default). Closures compare
    /// equal only when both are fake closures of the same function, scope,
    /// called scope and `$this` (`zend_closure_compare`).
    #[allow(clippy::unnecessary_wraps)] // fallible hook signature used by the object handlers
    pub(crate) fn internal_compare(&mut self, a: &Obj, b: &Obj) -> VmResult<Option<i32>> {
        let (Some(lhs), Some(rhs)) = (self.closure_data(a), self.closure_data(b)) else {
            return Ok(None);
        };
        let same_class = |l: Option<&Rc<Class>>, r: Option<&Rc<Class>>| match (l, r) {
            (Some(l), Some(r)) => Rc::ptr_eq(l, r),
            (None, None) => true,
            _ => false,
        };
        let same = lhs.fake
            && rhs.fake
            && match (&lhs.this, &rhs.this) {
                (Some(l), Some(r)) => Obj::ptr_eq(l, r),
                (None, None) => true,
                _ => false,
            }
            && same_class(lhs.called.as_ref(), rhs.called.as_ref())
            && same_class(lhs.scope.as_ref(), rhs.scope.as_ref())
            && matches!(
                (&lhs.func, &rhs.func),
                (crate::func::Func::User(_), crate::func::Func::User(_))
                    | (crate::func::Func::Builtin(_), crate::func::Func::Builtin(_))
            )
            && crate::closure::closure_callable_name(&lhs)
                == crate::closure::closure_callable_name(&rhs);
        Ok(Some(i32::from(!same)))
    }

    /// Copies internal state when cloning.
    pub(crate) fn clone_internal(&mut self, old: &Obj, new: &Obj) {
        if let Some(d) = self.closure_data(old) {
            object::set_internal(new, crate::closure::cloned_closure_data(&d));
        }
    }

    /// `zend_is_callable` (deprecations suppressed, exceptions discarded).
    pub(crate) fn is_callable_value(&mut self, v: &Value) -> bool {
        matches!(self.zend_is_callable(v, true), Ok(Ok(_)))
    }

    /// The callable name (`zend_get_callable_name_ex`).
    pub(crate) fn callable_name(&mut self, v: &Value) -> String {
        match v.kind() {
            Kind::Str(s) => s.to_string_lossy(),
            Kind::Array(arr) => {
                let target = arr.get(&ArrayKey::Int(0)).map(Value::deref);
                let method = arr.get(&ArrayKey::Int(1)).map(Value::deref);
                match (
                    arr.len(),
                    target.as_ref().map(Value::kind),
                    method.as_ref().map(Value::kind),
                ) {
                    (2, Some(Kind::Object(o)), Some(Kind::Str(m))) => {
                        format!("{}::{}", object::class_of(o).name, m.to_string_lossy())
                    }
                    (2, Some(Kind::Str(c)), Some(Kind::Str(m))) => {
                        format!("{}::{}", c.to_string_lossy(), m.to_string_lossy())
                    }
                    _ => "Array".to_string(),
                }
            }
            Kind::Object(o) => match object::internal::<crate::closure::ClosureData, _>(o, |d| {
                crate::closure::closure_callable_name(d)
            }) {
                Some(n) => n,
                None => format!("{}::__invoke", object::class_of(o).name),
            },
            Kind::Reference(r) => {
                let inner = r.get();
                self.callable_name(&inner)
            }
            _ => match v.to_zstr(self) {
                Ok(s) => s.to_string_lossy(),
                Err(_) => String::new(),
            },
        }
    }

    /// The reason a value is not callable (for "must be a valid callback").
    #[cold]
    pub(crate) fn callable_error(&mut self, v: &Value) -> String {
        match self.zend_is_callable(v, true) {
            Ok(Err(e)) => e,
            _ => "no array or string given".to_string(),
        }
    }
}

/// Equality of two backing values (both `int` or both `string`).
fn backing_eq(a: &Value, b: &Value) -> bool {
    match (a.kind(), b.kind()) {
        (Kind::Int(x), Kind::Int(y)) => x == y,
        (Kind::Str(x), Kind::Str(y)) => x.as_bytes() == y.as_bytes(),
        _ => false,
    }
}
