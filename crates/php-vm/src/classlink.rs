// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Class declaration and linking (`zend_do_inheritance`,
//! `zend_do_bind_traits`, interface implementation), class lookup with
//! autoloading, class constants and static properties.

use crate::class::{
    cflags, name_map_with_capacity, Class, ClassConst, ClassDecl, ClassKind, ConstExpr,
    InternalKind, Magic, NameMap, PropInfo, StaticProp, TraitRule,
};
use crate::class_table::KEPT_NUMBERS;
use crate::func::{flags, Func, Method, UserFunction};
use crate::name_map::NameQuery;
use crate::object;
use crate::opcode::ClassSpec;
use crate::vm::{Frame, FrameKind, Throw, Vm, VmResult};
use php_runtime::fiber_local::FiberLocal;
use php_runtime::{Value, ZStr};
use std::cell::{Cell, RefCell};
use std::ptr::NonNull;
use std::rc::{Rc, Weak};

/// Builds magic-method shortcuts from a method table.
pub(crate) fn build_magic(methods: &NameMap<Rc<Method>>) -> Magic {
    // Up to this many methods, one pass over the table that only looks at
    // `__` names is cheaper than sixteen hashed lookups.
    const SCAN_MAX: usize = 32;
    if methods.len() <= SCAN_MAX {
        let mut m = Magic::default();
        for (lc, method) in methods {
            if !lc.as_bytes().starts_with(b"__") {
                continue;
            }
            let slot = match lc.as_bytes() {
                b"__construct" => &mut m.construct,
                b"__destruct" => &mut m.destruct,
                b"__get" => &mut m.get,
                b"__set" => &mut m.set,
                b"__isset" => &mut m.isset,
                b"__unset" => &mut m.unset,
                b"__call" => &mut m.call,
                b"__callstatic" => &mut m.call_static,
                b"__tostring" => &mut m.to_string,
                b"__invoke" => &mut m.invoke,
                b"__clone" => &mut m.clone,
                b"__debuginfo" => &mut m.debug_info,
                b"__serialize" => &mut m.serialize,
                b"__unserialize" => &mut m.unserialize,
                b"__sleep" => &mut m.sleep,
                b"__wakeup" => &mut m.wakeup,
                _ => continue,
            };
            *slot = Some(method.clone());
        }
        return m;
    }
    let g = |n: &str| methods.get(n.as_bytes()).cloned();
    Magic {
        construct: g("__construct"),
        destruct: g("__destruct"),
        get: g("__get"),
        set: g("__set"),
        isset: g("__isset"),
        unset: g("__unset"),
        call: g("__call"),
        call_static: g("__callstatic"),
        to_string: g("__tostring"),
        invoke: g("__invoke"),
        clone: g("__clone"),
        debug_info: g("__debuginfo"),
        serialize: g("__serialize"),
        unserialize: g("__unserialize"),
        sleep: g("__sleep"),
        wakeup: g("__wakeup"),
        array_access: crate::class::ArrayAccessCache::default(),
        named: crate::class::NamedMethodCache::default(),
        traversal: crate::class::TraversalCache::default(),
    }
}

/// Whether `a` and `b` are one array, one object or one string: what a
/// registered callable is to a copy of it.
#[inline]
fn same_handle(a: &Value, b: &Value) -> bool {
    use php_runtime::Kind;
    match (a.kind(), b.kind()) {
        (Kind::Array(x), Kind::Array(y)) => php_runtime::ZArray::ptr_eq(x, y),
        (Kind::Object(x), Kind::Object(y)) => php_runtime::Obj::ptr_eq(x, y),
        (Kind::Str(x), Kind::Str(y)) => x.identity() == y.identity(),
        _ => false,
    }
}

/// Whether `a` and `b` name the same class.
#[inline]
fn same_name(a: &ZStr, b: &ZStr) -> bool {
    a.len() == b.len() && same_letters(a, b)
}

#[inline(never)]
fn same_letters(a: &ZStr, b: &ZStr) -> bool {
    a.as_bytes().eq_ignore_ascii_case(b.as_bytes())
}

/// Whether a class named `name` is being linked ([`unlinked_decl`]).
#[inline]
fn is_being_linked(name: &ZStr) -> bool {
    LINK_STATE.with(|st| st.borrow().linking.iter().any(|d| same_name(&d.name, name)))
}

impl Vm {
    /// Looks up a class, autoloading it if needed.
    pub fn lookup_class(&mut self, name: &ZStr) -> VmResult<Option<Rc<Class>>> {
        if let Some(c) = self.known_class(name) {
            return Ok(Some(c));
        }
        // The usual miss: a name asked for before when no class had it, and
        // none has now. (With a loader registered no startup declaration
        // waits to be installed: they are before any code runs.)
        if !self.autoloaders.is_empty() && self.is_known_missing(name) {
            return self.autoload(name);
        }
        self.lookup_class_by_key(name)
    }

    /// Whether no class is known to have the valid name `name`, seen without
    /// lower-casing it ([`ClassTable::lacks_asked`]). `false` says nothing,
    /// as it always does while the lookups of a link are recorded.
    ///
    /// [`ClassTable::lacks_asked`]: crate::class_table::ClassTable::lacks_asked
    #[inline]
    fn is_known_missing(&self, name: &ZStr) -> bool {
        self.classes.lacks_asked(name) && !LOGGING.with(Cell::get)
    }

    /// [`Vm::lookup_class`] of a class not remembered for `name`, with every
    /// case.
    #[inline(never)]
    fn lookup_class_by_key(&mut self, name: &ZStr) -> VmResult<Option<Rc<Class>>> {
        if let Some(c) = self.class_by_spelling(name) {
            return Ok(Some(c));
        }
        let bytes = name
            .as_bytes()
            .strip_prefix(b"\\")
            .unwrap_or(name.as_bytes());
        // `zend_lookup_class_ex`: a class being linked sits unlinked in the
        // class table: it is not found, and not autoloaded either.
        if unlinked_decl(bytes).is_some() {
            return Ok(None);
        }
        if !Self::installing_is_empty()
            && self.declare_installing(&ZStr::from(bytes).to_ascii_lowercase())?
        {
            return Ok(self.find_class(bytes));
        }
        // No loader: the miss stands.
        if self.autoloaders.is_empty() || !is_valid_class_name(bytes) {
            return Ok(None);
        }
        // (The name as it is, unless it starts with a backslash.)
        let bare = if bytes.len() == name.len() {
            name.clone()
        } else {
            ZStr::from(bytes)
        };
        let suspended = SuspendedLink::begin();
        let r = self.autoload(&bare);
        suspended.end();
        let c = r?;
        if c.is_some() {
            with_lc(bytes, |lc| note_lookup(lc, c.as_ref()));
        }
        Ok(c)
    }

    /// The declared class `name` spells, in whatever case. One found by the
    /// name it was declared with is remembered for it, and so is a name no
    /// class has.
    #[inline(never)]
    fn class_by_spelling(&self, name: &ZStr) -> Option<Rc<Class>> {
        let bytes = name
            .as_bytes()
            .strip_prefix(b"\\")
            .unwrap_or(name.as_bytes());
        let (found, lc_hash) = with_lc(bytes, |lc| {
            let hash = php_runtime::string::hash_of(lc);
            let c = self.classes.get_hashed(lc, hash);
            note_lookup(lc, c);
            (c.cloned(), hash)
        });
        if let Some(c) = &found {
            self.classes.remember(name, c);
        } else if name.is_permanent() && bytes.len() == name.len() && is_valid_class_name(bytes) {
            self.classes.note_asked(name, lc_hash);
        }
        found
    }

    /// The declared class of key `lc`, its name in lower case.
    #[inline]
    pub(crate) fn class_by_key(&self, lc: &ZStr) -> Option<Rc<Class>> {
        let c = self.classes.get(lc)?;
        note_lookup(lc.as_bytes(), Some(c));
        Some(c.clone())
    }

    /// [`Vm::class_by_key`], a class that is not there recorded too while the
    /// lookups of a link are.
    #[inline]
    pub(crate) fn find_class_by_key(&self, lc: &ZStr) -> Option<&Rc<Class>> {
        let c = self.classes.get(lc);
        note_lookup(lc.as_bytes(), c);
        c
    }

    /// The class the table remembers for `name` ([`ClassTable::known`]).
    /// While the lookups of a link are recorded it is recorded as the
    /// lookup by its lower-case name is: that name found this class.
    ///
    /// [`ClassTable::known`]: crate::class_table::ClassTable::known
    #[inline]
    pub(crate) fn known_class<Q: NameQuery + ?Sized>(&self, name: &Q) -> Option<Rc<Class>> {
        let c = self.classes.known(name)?;
        note_lookup(c.lc_name.as_bytes(), Some(c));
        Some(c.clone())
    }

    /// [`Vm::find_class`] of a string: a class asked for again by the name
    /// it was declared with is found without lower-casing it.
    pub fn find_class_named(&self, name: &ZStr) -> Option<Rc<Class>> {
        if let Some(c) = self.known_class(name) {
            return Some(c);
        }
        if self.is_known_missing(name) {
            return None;
        }
        self.class_by_spelling(name)
    }

    /// Looks up a class without autoloading.
    pub fn find_class(&self, name: &[u8]) -> Option<Rc<Class>> {
        let bytes = name.strip_prefix(b"\\").unwrap_or(name);
        with_lc(bytes, |lc| {
            let c = self.classes.get(lc).cloned();
            note_lookup(lc, c.as_ref());
            c
        })
    }

    /// Runs the class loaders for `name`, a valid class name that no class
    /// has: the class one of them declared.
    #[inline(never)]
    fn autoload(&mut self, name: &ZStr) -> VmResult<Option<Rc<Class>>> {
        php_memlimit::lasting(|| self.autoload_here(name))
    }

    fn autoload_here(&mut self, name: &ZStr) -> VmResult<Option<Rc<Class>>> {
        // `zend_lookup_class_ex`: a class being linked sits unlinked in the
        // class table: it is not found, and not autoloaded either. Nor is a
        // class whose own autoload runs (`EG(in_autoload)`).
        if is_being_linked(name) || self.autoloading.iter().any(|a| same_name(&a.name, name)) {
            return Ok(None);
        }
        self.autoloading.push(crate::vm::Autoload {
            name: name.clone(),
            depth: self.frames.len(),
        });
        // No override while the loaders run.
        let previous = self.zend_filename_override.take();
        let r = self.run_class_loaders(name);
        self.zend_filename_override = previous;
        // Nested autoloads end innermost first: it is the last one, unless a
        // fiber was left in the middle of one.
        if self
            .autoloading
            .last()
            .is_some_and(|a| ZStr::ptr_eq(&a.name, name))
        {
            self.autoloading.pop();
        } else {
            self.end_outer_autoload(name);
        }
        r
    }

    /// Takes `name` off [`Vm::autoloading`] where it is not the last.
    #[cold]
    #[inline(never)]
    fn end_outer_autoload(&mut self, name: &ZStr) {
        if let Some(i) = self
            .autoloading
            .iter()
            .rposition(|a| same_name(&a.name, name))
        {
            self.autoloading.remove(i);
        }
    }

    /// `zend_perform_class_autoload`: calls the registered loaders until
    /// the class exists. The live table is walked, as loaders may be
    /// registered or unregistered by a running loader: one added at the
    /// end is still called for this class, a removed one is skipped.
    fn run_class_loaders(&mut self, name: &ZStr) -> VmResult<Option<Rc<Class>>> {
        let mut pos = 0;
        while let Some(loader) = self.autoloaders.get(pos) {
            // The callable kept to find the loader again (`is_same`), and
            // for what it holds while it runs.
            let callable = loader.callable.clone();
            let arg = Value::Str(name.clone());
            let version = self.classes.version();
            // A plain closure, function or public method on C's ops is
            // called on C's frame at once (`zend_call_known_fcc`), without
            // a copy of its resolved call.
            if let Some((oa, this_word, has_this)) = self.loader_call(pos, &callable) {
                // SAFETY: `callable` holds the closure or object while it
                // runs (a function or class stays declared to the end of the
                // request), and the op array takes nothing by reference.
                let r = unsafe {
                    crate::zend_execute::call_plain_fast(
                        self,
                        &*oa,
                        this_word,
                        has_this,
                        &mut [arg],
                    )
                };
                let closure = callable
                    .as_object()
                    .filter(|o| object::data(o).class.internal == InternalKind::Closure);
                // SAFETY: `callable` holds the object of `this_word`.
                unsafe {
                    crate::zend_execute::released_callee(closure, this_word, has_this);
                }
                r?;
            } else {
                self.call_loader(pos, &callable, arg)?;
            }
            // (An unchanged class table still has no such class.)
            if self.classes.version() != version {
                if let Some(c) = self.loaded_class(name) {
                    return Ok(Some(c));
                }
            }
            // (The loader in its place holds the very array, object or
            // string `callable` is a copy of: seen without comparing them.)
            let in_place = self
                .autoloaders
                .get(pos)
                .is_some_and(|l| same_handle(&l.callable, &callable));
            pos = if in_place {
                pos + 1
            } else {
                self.next_loader(pos, &callable)
            };
        }
        Ok(None)
    }

    /// The call of the loader at `pos`, whose callable is `callable`, when
    /// it needs no more than a frame.
    #[inline]
    fn loader_call(
        &self,
        pos: usize,
        callable: &Value,
    ) -> Option<(*const crate::zend_execute::OpArray, u64, bool)> {
        if self.current_execute_data.is_null() || self.fake_scope.is_some() {
            return None;
        }
        let loader = self.autoloaders.get(pos)?;
        // SAFETY: made from the loader's own `fcc`, which it still holds.
        if let Some(call) = loader.direct.get().and_then(|d| unsafe { d.call() }) {
            return Some(call);
        }
        self.resolve_loader(loader, callable)
    }

    /// [`Vm::loader_call`] worked out: kept with the loader when it was
    /// resolved as it was registered.
    #[inline(never)]
    fn resolve_loader(
        &self,
        loader: &crate::vm::ClassLoader,
        callable: &Value,
    ) -> Option<(*const crate::zend_execute::OpArray, u64, bool)> {
        let call = loader.fcc.as_ref()?;
        if let Some(fast) = crate::zend_execute::registered_fast_call(self, callable, call) {
            loader.direct.set(Some(crate::vm::DirectLoader::new(
                fast,
                call.scope.as_ref(),
            )));
            return Some(fast);
        }
        // (Only a closure is asked for here: a name could mean another
        // method in this scope than in the registering one, a protected one
        // for `__call`.)
        callable.as_object()?;
        crate::zend_execute::resolve_fast_callable(self, callable)
    }

    /// Calls the loader at `pos` when a frame is not all it needs.
    #[cold]
    #[inline(never)]
    fn call_loader(&mut self, pos: usize, callable: &Value, arg: Value) -> VmResult<()> {
        if let Some(mut call) = self.autoloaders.get(pos).and_then(|l| l.fcc.clone()) {
            call.args = std::iter::once(arg).collect();
            self.call_pending(call)?;
        } else {
            self.call_value(callable, vec![arg])?;
        }
        Ok(())
    }

    /// The class `name` a loader has just declared, if it did: most are
    /// declared under the name asked for.
    #[inline]
    fn loaded_class(&self, name: &ZStr) -> Option<Rc<Class>> {
        match self.classes.known(name) {
            Some(c) => Some(c.clone()),
            None => self.loaded_by_spelling(name),
        }
    }

    /// [`Vm::loaded_class`] by the lower-case name: an alias, a name written
    /// otherwise.
    #[inline(never)]
    fn loaded_by_spelling(&self, name: &ZStr) -> Option<Rc<Class>> {
        with_lc(name.as_bytes(), |lc| self.classes.get(lc).cloned())
    }

    /// `zend_hash_move_forward_ex` from the slot called: past the
    /// successor of a loader that unregistered itself (its slot is
    /// empty, the move starts at the next live one), and to the same
    /// loader again when one was prepended. Only loaders removed
    /// before it leave its slot where it was.
    /// (No two are the same: one still in its place is not looked for.)
    #[cold]
    #[inline(never)]
    fn next_loader(&self, pos: usize, callable: &Value) -> usize {
        let is_it = |l: &crate::vm::ClassLoader| {
            same_handle(&l.callable, callable)
                || php_runtime::ops::is_identical(&l.callable, callable).unwrap_or(false)
        };
        if self.autoloaders.get(pos).is_some_and(is_it) {
            return pos + 1;
        }
        self.autoloaders
            .iter()
            .position(is_it)
            .map_or(pos, |i| i.min(pos))
            + 1
    }

    /// Looks up a class or throws `Class "X" not found`.
    pub(crate) fn lookup_class_or_error(&mut self, name: &ZStr) -> VmResult<Rc<Class>> {
        match self.lookup_class(name)? {
            Some(c) => Ok(c),
            None => Err(self.class_not_found(name)),
        }
    }

    #[cold]
    #[inline(never)]
    fn class_not_found(&mut self, name: &ZStr) -> Throw {
        self.make_throw(
            "Error",
            &format!(
                "Class \"{}\" not found",
                crate::errors::diag(name.as_bytes())
            ),
        )
    }

    /// Resolves a [`ClassSpec`] at runtime.
    #[inline]
    pub(crate) fn resolve_class_spec(&mut self, spec: &ClassSpec) -> VmResult<Rc<Class>> {
        match spec {
            ClassSpec::SelfClass => match self.scope() {
                Some(c) => Ok(c),
                None => Err(self.make_throw(
                    "Error",
                    "Cannot access \"self\" when no class scope is active",
                )),
            },
            ClassSpec::Parent => match self.scope() {
                Some(c) => match &c.parent {
                    Some(p) => Ok(p.clone()),
                    None => Err(self.make_throw(
                        "Error",
                        "Cannot access \"parent\" when current class scope has no parent",
                    )),
                },
                None => Err(self.make_throw(
                    "Error",
                    "Cannot access \"parent\" when no class scope is active",
                )),
            },
            ClassSpec::Static => {
                let c = self.called_scope();
                match c {
                    Some(c) => Ok(c),
                    None => Err(self.make_throw(
                        "Error",
                        "Cannot access \"static\" when no class scope is active",
                    )),
                }
            }
        }
    }

    // ------------------------------------------------------------------
    // Constants
    // ------------------------------------------------------------------

    /// Evaluates a constant expression in a class scope.
    pub(crate) fn eval_const_expr(
        &mut self,
        e: &ConstExpr,
        scope: Option<&Rc<Class>>,
    ) -> VmResult<Value> {
        match e {
            ConstExpr::Value(v) => Ok(v.clone()),
            // Made outside the request's heap, as C's `MINIT` makes it, and
            // of no script, though one that is linked may ask for it.
            ConstExpr::Native(f) => Ok(php_memlimit::lasting(|| php_memlimit::persistent(f))),
            ConstExpr::Code(code) => {
                // On C's ops: a call of the expression's op array in the
                // class's scope (`zend_ast_evaluate`'s `scope`).
                if let Some(oa) = code.zend.get() {
                    let oa: *const crate::zend_execute::OpArray = &raw const *oa;
                    // SAFETY: `code` (the caller's expression) holds the op
                    // array while it runs; the scope set for the call is
                    // put back after it.
                    // (`EG(fake_scope)` is not the expression's: a constant
                    // evaluated for another class's update has its own.)
                    let fake = self.fake_scope.take();
                    // A bare constant (`ZEND_AST_CONSTANT`) is resolved by
                    // `zval_update_constant_ex` itself.
                    // SAFETY: as below.
                    let expr = unsafe { &*oa };
                    if crate::zend_execute::is_bare_constant_op_array(expr) {
                        let r = crate::zend_execute::fetch_bare_constant(self, expr);
                        self.fake_scope = fake;
                        return r;
                    }
                    // `zend_ast_evaluate_ex`: with a scope, the executed
                    // location is the expression's while it is evaluated.
                    let over = scope.is_some().then(|| {
                        (
                            expr.filename.clone(),
                            crate::zend_execute::const_expr_line(expr),
                        )
                    });
                    let previous = match over {
                        Some(o) => Some(self.zend_filename_override.replace(o)),
                        None => None,
                    };
                    // SAFETY: as above: `code` holds the op array while it runs.
                    let r = unsafe {
                        // (The cache's first use in a request clears the
                        // scope with it: made this request's first.)
                        crate::zend_execute::fresh_run_time_cache(&*oa);
                        let own = (*oa).own_state();
                        let was = own.scope();
                        own.set_scope(scope.map_or(0, |c| Rc::as_ptr(c) as usize));
                        let r = crate::zend_execute::call_function(
                            self,
                            &*oa,
                            None,
                            scope,
                            false,
                            &mut [],
                            None,
                        );
                        own.set_scope(was);
                        r
                    };
                    if let Some(previous) = previous {
                        self.zend_filename_override = previous;
                    }
                    self.fake_scope = fake;
                    return r;
                }
                let mut f = Frame::new(code.clone(), FrameKind::ConstExpr);
                *f.scope_mut() = scope.cloned();
                *f.called_mut() = scope.cloned();
                self.frames.push(f);
                let base = self.frames.len() - 1;
                self.execute(base)
            }
        }
    }

    /// `zend_get_class_constant_ex`, a constant expression's fetch of a
    /// class constant (`ZEND_AST_CLASS_CONST`): the constant marked while
    /// it is evaluated (a fetch of it from inside is "Cannot declare
    /// self-referencing constant"), the class named `shown`, as written,
    /// in its errors.
    pub(crate) fn class_constant_in_const_expr(
        &mut self,
        cls: &Rc<Class>,
        name: &ZStr,
        shown: Option<&ZStr>,
    ) -> VmResult<Value> {
        self.class_constant_ex(cls, name, shown, true)
    }

    /// Reads a class constant (evaluating it lazily).
    pub(crate) fn class_constant(&mut self, cls: &Rc<Class>, name: &ZStr) -> VmResult<Value> {
        self.class_constant_ex(cls, name, None, true)
    }

    /// `zend_update_class_constant` (from `zend_update_class_constants`):
    /// evaluates a constant without marking it as visited, so a nested
    /// read of it (say, from an autoloader) evaluates it again.
    pub(crate) fn update_class_constant(&mut self, cls: &Rc<Class>, name: &ZStr) -> VmResult<()> {
        self.class_constant_ex(cls, name, None, false)?;
        Ok(())
    }

    /// [`Self::class_constant`] with the class named `shown` in errors
    /// (instead of its resolved name) and optional recursion marking of an
    /// unevaluated constant (`mark`).
    fn class_constant_ex(
        &mut self,
        cls: &Rc<Class>,
        name: &ZStr,
        shown: Option<&ZStr>,
        mark: bool,
    ) -> VmResult<Value> {
        let shown_name = |c: &ZStr| shown.map_or_else(|| object::display_name(c), Clone::clone);
        if name.as_bytes() == b"class" {
            return Ok(Value::Str(cls.name.clone()));
        }
        let Some(c) = cls.find_const(&name).cloned() else {
            return Err(self.make_throw(
                "Error",
                &format!(
                    "Undefined constant {}::{}",
                    crate::errors::diag(shown_name(&cls.name).as_bytes()),
                    crate::errors::diag(name.as_bytes())
                ),
            ));
        };
        // Visibility.
        if c.flags & flags::VISIBILITY != flags::PUBLIC {
            let scope = self.scope();
            let decl = self.find_class_named(&c.class);
            let ok = match (c.flags & flags::VISIBILITY, &scope, &decl) {
                (flags::PRIVATE, Some(s), Some(d)) => Rc::ptr_eq(s, d),
                (flags::PROTECTED, Some(s), Some(d)) => s.is_subclass_of(d) || d.is_subclass_of(s),
                _ => false,
            };
            if !ok {
                let vis = if c.flags & flags::PRIVATE != 0 {
                    "private"
                } else {
                    "protected"
                };
                return Err(self.make_throw(
                    "Error",
                    &format!(
                        "Cannot access {vis} constant {}::{}",
                        shown_name(&cls.name),
                        name.to_string_lossy()
                    ),
                ));
            }
        }
        if let Some(v) = c.value.borrow().as_ref() {
            return Ok(v.clone());
        }
        if c.is_case {
            let c = c.clone();
            return self.enum_case_alone(cls, &c);
        }
        if c.evaluating.get() {
            return Err(self.make_throw(
                "Error",
                &format!(
                    "Cannot declare self-referencing constant {}::{}",
                    shown_name(&c.class),
                    name.to_string_lossy()
                ),
            ));
        }
        if mark {
            c.evaluating.set(true);
        }
        let decl = self
            .find_class_named(&c.class)
            .unwrap_or_else(|| cls.clone());
        let r = self.eval_const_expr(&c.expr, Some(&decl));
        if mark {
            c.evaluating.set(false);
        }
        let mut v = r?;
        if let Some(ty) = &c.ty {
            let ctx = crate::typecheck::TypeCtx {
                scope: Some(&decl),
                called: Some(&decl),
                strict: true,
                internal_arg: None,
            };
            let ty = ty.clone();
            if !self.verify_type(&ty, &mut v, &ctx)? {
                return Err(self.make_throw(
                    "TypeError",
                    &format!(
                        "Cannot assign {} to class constant {}::{} of type {}",
                        crate::typecheck::given_type(&v),
                        object::display_name(&c.class),
                        name.to_string_lossy(),
                        ty.to_php_string()
                    ),
                ));
            }
        }
        *c.value.borrow_mut() = Some(v.clone());
        self.written.note_const(&c);
        Ok(v)
    }

    /// Defines a global constant (`const X = ...;` / `define`), as
    /// `zend_register_constant()` (`Zend/zend_constants.c`) does: the table
    /// is keyed by the canonical name (the namespace part lowercased), the
    /// declared spelling is kept for display in [`Vm::const_names`], and a
    /// constant whose name differs only in the case of its namespace counts
    /// as the same one ([`Vm::find_global_constant`]). The "already
    /// defined" warning names the lowercased form, as php-src's key.
    pub(crate) fn declare_constant(&mut self, name: ZStr, v: Value) -> VmResult<bool> {
        let plain = !name.as_bytes().contains(&b'\\');
        let short = if plain {
            name.as_bytes()
        } else {
            name.as_bytes()
                .rsplit(|&c| c == b'\\')
                .next()
                .unwrap_or_default()
        };
        // (`_`, `is`, `let`: no longer name comes into question.)
        if short.len() <= 3 {
            if short == b"_" {
                self.deprecated("Calling a constant \"_\" is deprecated since 8.6")?;
            } else if short.eq_ignore_ascii_case(b"let") {
                self.deprecated("Calling a constant \"let\" is deprecated since 8.6")?;
            } else if short.eq_ignore_ascii_case(b"is") {
                self.deprecated("Calling a constant \"is\" is deprecated since 8.6")?;
            }
        }
        let key = if plain {
            name.clone()
        } else {
            constant_table_key(&name)
        };
        let known = if plain {
            self.constants.contains_key(&name)
                || (matches!(short.len(), 4 | 5) && self.find_special_constant(short).is_some())
        } else {
            self.find_global_constant(key.as_bytes()).is_some()
        };
        if known {
            self.warning(&format!(
                "Constant {} already defined, this will be an error in PHP 9",
                php_runtime::message::text(&constant_key(name.as_bytes()))
            ))?;
            return Ok(false);
        }
        if !plain && key != name {
            self.const_names.insert(key.clone(), name.clone());
        }
        self.user_constants.push(key.clone());
        // The name joins persistent VM state: if it is an interned script
        // literal (as `define()`'s argument is), it must outlive the
        // request scope the script ran in.
        php_runtime::ZStr::permanentize(&name);
        php_runtime::ZStr::permanentize(&key);
        let (file, _) = self.current_location();
        self.const_files.insert(key.clone(), file);
        // User constants never enter `ct_constants`; avoid bumping the internal
        // constants version so `ct_constants` stays valid across requests.
        self.constants.inner_mut_unversioned().insert_new(key, v);
        Ok(true)
    }

    /// Finds a global constant by name the way `zend_get_constant_ex()`
    /// (`Zend/zend_constants.c`) does for a non-class name: the namespace
    /// part of a namespaced name is case-insensitive, the constant's own
    /// name is not (`defined('NS\\nc')` does not find `NS\\NC`). Every key
    /// in the table is canonical (its namespace lowercased, as
    /// `zend_register_constant()` keys it), so a direct probe and one
    /// lowercased probe decide the name. Returns the table's key and the
    /// value.
    pub(crate) fn find_global_constant(&self, name: &[u8]) -> Option<(&ZStr, &Value)> {
        if let Some(kv) = self.constants.get_key_value(name) {
            return Some(kv);
        }
        match constant_key(name) {
            std::borrow::Cow::Owned(k) => self.constants.get_key_value(k.as_slice()),
            std::borrow::Cow::Borrowed(_) if !name.contains(&b'\\') => {
                self.find_special_constant(name)
            }
            std::borrow::Cow::Borrowed(_) => None,
        }
    }

    /// `zend_get_special_const()`: `true`, `false` and `null` name the
    /// `TRUE`, `FALSE` and `NULL` constants in any case.
    #[cold]
    #[inline(never)]
    fn find_special_constant(&self, name: &[u8]) -> Option<(&ZStr, &Value)> {
        let key: &[u8] = if name.eq_ignore_ascii_case(b"true") {
            b"TRUE"
        } else if name.eq_ignore_ascii_case(b"false") {
            b"FALSE"
        } else if name.eq_ignore_ascii_case(b"null") {
            b"NULL"
        } else {
            return None;
        };
        self.constants.get_key_value(key)
    }

    /// `zend_quick_get_constant` of a global name in no namespace (C's ops'
    /// `ZEND_FETCH_CONSTANT`): the constant (its deprecation raised), or the
    /// "Undefined constant" `Error`.
    pub(crate) fn fetch_constant_named(&mut self, n: &ZStr) -> VmResult<Value> {
        if let Some(v) = self.constants.get(n).cloned() {
            self.constant_deprecation(n)?;
            return Ok(v);
        }
        Err(self.make_throw(
            "Error",
            &format!(
                "Undefined constant \"{}\"",
                crate::errors::diag(n.as_bytes())
            ),
        ))
    }

    // ------------------------------------------------------------------
    // Static properties
    // ------------------------------------------------------------------

    /// The slow path of [`Vm::static_prop_cell`] when `cls` has no static
    /// `$name`: Zend checks visibility even when the declaration is not
    /// static, and `properties_info` also carries an ancestor's private
    /// statics, so `B::$x` naming `A`'s private `$x` is a visibility error
    /// (or `A`'s own slot when accessed from `A`).
    #[cold]
    #[inline(never)]
    fn static_prop_miss(&mut self, cls: &Rc<Class>, name: &ZStr) -> VmResult<StaticProp> {
        if let Some(pi) = cls.prop_map.get(name) {
            let scope = self.scope();
            let mut decl = self.find_class_named(&pi.class);
            if pi.flags & flags::PROTECTED != 0 {
                while let Some(parent) = decl.as_ref().and_then(|d| d.parent.clone()) {
                    if parent.prop_map.get(name).is_some_and(|p| {
                        p.visibility() != flags::PRIVATE && p.flags & flags::STATIC == 0
                    }) {
                        decl = Some(parent);
                    } else {
                        break;
                    }
                }
            }
            let accessible = match (pi.flags & flags::VISIBILITY, &scope, &decl) {
                (flags::PUBLIC, _, _) => true,
                (flags::PRIVATE, Some(s), Some(d)) => Rc::ptr_eq(s, d),
                (flags::PROTECTED, Some(s), Some(d)) => s.is_subclass_of(d) || d.is_subclass_of(s),
                _ => false,
            };
            if !accessible {
                let vis = if pi.flags & flags::PRIVATE != 0 {
                    "private"
                } else {
                    "protected"
                };
                return Err(self.make_throw(
                    "Error",
                    &format!(
                        "Cannot access {vis} property {}::${}",
                        object::display_name(&cls.name),
                        name.to_string_lossy()
                    ),
                ));
            }
        }
        inherited_private_static(cls, name.as_bytes()).ok_or_else(|| {
            self.make_throw(
                "Error",
                &format!(
                    "Access to undeclared static property {}::${}",
                    crate::errors::diag(object::display_name(&cls.name).as_bytes()),
                    crate::errors::diag(name.as_bytes())
                ),
            )
        })
    }

    /// The storage slot of `A::$name` for `isset()`/`empty()`
    /// (`zend_std_get_static_property_with_info` with `BP_VAR_IS`): an
    /// undeclared or inaccessible static property yields no slot instead
    /// of an error. One lookup for the common (public, declared) case.
    pub(crate) fn static_prop_cell_is(
        &mut self,
        cls: &Rc<Class>,
        name: &ZStr,
    ) -> VmResult<Option<Rc<RefCell<Value>>>> {
        if let Some(sp) = cls.find_static(&name) {
            if sp.flags & flags::VISIBILITY == flags::PUBLIC {
                return self.static_prop_slot(cls, name, sp, false).map(Some);
            }
        }
        self.static_prop_cell_is_slow(cls, name)
    }

    #[cold]
    #[inline(never)]
    fn static_prop_cell_is_slow(
        &mut self,
        cls: &Rc<Class>,
        name: &ZStr,
    ) -> VmResult<Option<Rc<RefCell<Value>>>> {
        let Some(sp) = cls
            .find_static(&name)
            .cloned()
            .or_else(|| inherited_private_static(cls, name.as_bytes()))
        else {
            return Ok(None);
        };
        if sp.flags & flags::VISIBILITY != flags::PUBLIC {
            let scope = self.scope();
            let decl = self.static_decl_class(cls, &sp.class);
            let ok = match (sp.flags & flags::VISIBILITY, &scope, &decl) {
                (flags::PRIVATE, Some(s), Some(d)) => Rc::ptr_eq(s, d),
                (flags::PROTECTED, Some(s), Some(d)) => s.is_subclass_of(d) || d.is_subclass_of(s),
                _ => false,
            };
            if !ok {
                return Ok(None);
            }
        }
        self.static_prop_slot(cls, name, &sp, false).map(Some)
    }

    /// The storage slot of `A::$name`, uninitialized or not (Reflection).
    #[inline]
    pub(crate) fn static_prop_cell(
        &mut self,
        cls: &Rc<Class>,
        name: &ZStr,
    ) -> VmResult<Rc<RefCell<Value>>> {
        self.static_prop_cell_flags(cls, name, false)
            .map(|(cell, _)| cell)
    }

    /// The storage slot of `A::$name` to be read (`BP_VAR_R`).
    #[inline]
    pub(crate) fn static_prop_cell_read(
        &mut self,
        cls: &Rc<Class>,
        name: &ZStr,
    ) -> VmResult<Rc<RefCell<Value>>> {
        self.static_prop_cell_flags(cls, name, true)
            .map(|(cell, _)| cell)
    }

    /// The class that declares a static property of `cls` named `class`
    /// (`StaticProp::class`): `cls` or one of its parents, found along the
    /// chain by name before the class table is asked (a lookup by name,
    /// ~250 instructions, on each access to a non-public static).
    fn static_decl_class(&self, cls: &Rc<Class>, class: &ZStr) -> Option<Rc<Class>> {
        std::iter::successors(Some(cls), |c| c.parent.as_ref())
            .find(|c| crate::props::same_class_name(&c.name, class))
            .cloned()
            .or_else(|| self.find_class(class.as_bytes()))
    }

    /// [`Vm::static_prop_cell`] with the property's flags (for the set
    /// visibility check of a write). `reads` (`BP_VAR_R`, `BP_VAR_RW`): an
    /// uninitialized typed property is an error.
    pub(crate) fn static_prop_cell_flags(
        &mut self,
        cls: &Rc<Class>,
        name: &ZStr,
        reads: bool,
    ) -> VmResult<(Rc<RefCell<Value>>, u32)> {
        // One lookup on the hot path, borrowing from `cls` (owned by the
        // caller, not the VM); misses (instance-property visibility errors,
        // ancestors' private statics, undeclared) are cold.
        let missed;
        let sp = if let Some(sp) = cls.find_static(&name) {
            sp
        } else {
            missed = self.static_prop_miss(cls, name)?;
            &missed
        };
        if sp.flags & flags::VISIBILITY != flags::PUBLIC {
            let scope = self.scope();
            let decl = self.static_decl_class(cls, &sp.class);
            let ok = match (sp.flags & flags::VISIBILITY, &scope, &decl) {
                (flags::PRIVATE, Some(s), Some(d)) => Rc::ptr_eq(s, d),
                (flags::PROTECTED, Some(s), Some(d)) => s.is_subclass_of(d) || d.is_subclass_of(s),
                _ => false,
            };
            if !ok {
                let vis = if sp.flags & flags::PRIVATE != 0 {
                    "private"
                } else {
                    "protected"
                };
                return Err(self.make_throw(
                    "Error",
                    &format!(
                        "Cannot access {vis} property {}::${}",
                        object::display_name(&cls.name),
                        name.to_string_lossy()
                    ),
                ));
            }
        }
        let fl = sp.flags;
        self.static_prop_slot(cls, name, sp, reads)
            .map(|cell| (cell, fl))
    }

    /// The tail of a static property fetch once `sp` is known accessible:
    /// lazy default evaluation, the error of an uninitialized one that is
    /// read (`reads`), the trait deprecation and the slot.
    #[inline]
    fn static_prop_slot(
        &mut self,
        cls: &Rc<Class>,
        name: &ZStr,
        sp: &StaticProp,
        reads: bool,
    ) -> VmResult<Rc<RefCell<Value>>> {
        // `zend_update_class_constants`: the first access evaluates all the
        // class has, whichever property it is for.
        if cls.awaits_update() {
            self.class_defaults(cls)?;
        }
        if !sp.initialized.get() {
            self.init_static_prop(cls, sp)?;
        }
        if reads && crate::typed_refs::static_cell_uninit(&sp.cell) {
            return Err(self.uninit_static_error(&sp.class, name));
        }
        if cls.is_trait() {
            self.error(
                crate::errors::level::DEPRECATED,
                &format!(
                    "Accessing static trait property {}::${} is deprecated, it should only be accessed on a class using the trait",
                    cls.name,
                    name.to_string_lossy()
                ),
            )?;
        }
        // (From here on a caller may write to the slot.)
        self.written.note_static(sp, self.request_id);
        crate::typed_refs::note_static_prop(sp);
        Ok(sp.cell.clone())
    }

    // ------------------------------------------------------------------
    // Functions
    // ------------------------------------------------------------------

    /// Declares a user function.
    pub(crate) fn declare_function(&mut self, f: &Rc<UserFunction>) -> VmResult<()> {
        self.declare_function_as(f, f.name.to_ascii_lowercase())
    }

    /// [`Vm::declare_function`] under `lc`, the function's lower-case name
    /// as the compiler has it (`do_bind_function`'s `lcname`, the literal
    /// of `ZEND_DECLARE_FUNCTION`): the same string in every request, with
    /// its hash, where lower-casing the name makes a new one each time.
    pub(crate) fn declare_function_as(&mut self, f: &Rc<UserFunction>, lc: ZStr) -> VmResult<()> {
        debug_assert_eq!(lc, f.name.to_ascii_lowercase());
        if let Some(existing) = self.functions.get(&lc) {
            // `preload_remove_declares`: a preloaded declaration is gone.
            if self.is_preloaded_function(f) {
                return Ok(());
            }
            let msg = match existing {
                Func::User(u) => format!(
                    "Cannot redeclare function {}() (previously declared in {}:{})",
                    f.name, u.code.filename, u.line_start
                ),
                Func::Builtin(_) => format!("Cannot redeclare function {}()", f.name),
            };
            return Err(self.fatal_at(&msg, f.line_start));
        }
        self.observer_declared(&lc, false);
        self.functions.insert(lc, Func::User(f.clone()));
        crate::func::bump_func_table_version();
        Ok(())
    }

    // ------------------------------------------------------------------
    // Class declaration
    // ------------------------------------------------------------------

    /// Declares (links) a class from its compiled declaration.
    pub(crate) fn declare_class(
        &mut self,
        decl: &Rc<ClassDecl>,
        is_anon: bool,
    ) -> VmResult<Rc<Class>> {
        if let Some(c) = self.bound_decls.get(&(Rc::as_ptr(decl) as usize)) {
            return Ok(c.clone());
        }
        if let Some(c) = self.declare_kept(decl, false) {
            return Ok(c);
        }
        if let Err(guard) = self.load_and_hand_out(decl)? {
            return self.declare_class_linking(decl, is_anon, guard);
        }
        let cls = decl.kept.entry().ok_or(Throw::Fatal)?.cls.clone();
        self.bound_decls
            .insert(Rc::as_ptr(decl) as usize, cls.clone());
        Ok(cls)
    }

    /// For a declaration that is not bound and whose class could not be
    /// handed out at once: loads what it extends and uses, after which most
    /// can be, and are, not bound to the declaration. `Err` leaves the
    /// class to be linked ([`Vm::declare_class_linking`]).
    #[inline(never)]
    fn load_and_hand_out(
        &mut self,
        decl: &Rc<ClassDecl>,
    ) -> VmResult<Result<(), Option<LinkingGuard>>> {
        if self.classes.contains_key(&decl.lc_name) {
            return Err(self.class_redeclared(decl));
        }
        // `zend_do_link_class`: the dependencies are fetched (and
        // autoloaded) first, the class linking meanwhile (C has it in the
        // class table, unlinked); then the inheritance cache is asked; then
        // the class is linked. A declaration whose dependencies are all
        // loaded needs no guard (its clone of the declaration would write
        // the declaration's count, a page a php-fpm worker shares).
        let guard = (!self.link_dependencies_loaded(decl)).then(|| LinkingGuard::enter(decl));
        self.fetch_link_dependencies(decl)?;
        // (A usual link has nothing more to do than to be handed out, as
        // [`Vm::reuse_linked_class`] and what follows it below do.)
        if guard.is_some() && self.hand_out_kept(decl, false) {
            return Ok(Ok(()));
        }
        Ok(Err(guard))
    }

    /// `ZEND_DECLARE_CLASS` of a class that could not be handed out at
    /// once and is not bound; nor is it afterwards.
    fn declare_class_loading(&mut self, decl: &Rc<ClassDecl>) -> VmResult<()> {
        if let Err(guard) = self.load_and_hand_out(decl)? {
            self.declare_class_linking(decl, false, guard)?;
            self.bound_decls.remove(&(Rc::as_ptr(decl) as usize));
        }
        Ok(())
    }

    /// Declares the class of a file with nothing else in it, whose name is
    /// free, after the classes [`Vm::hand_out`] found missing. It keeps the
    /// place in the declaration order it had before them
    /// ([`Vm::order_unit_classes`]).
    pub(crate) fn declare_alone_loading(&mut self, decl: &Rc<ClassDecl>) -> VmResult<()> {
        let at = self.class_order.len();
        self.class_order.push(decl.lc_name.clone());
        self.declare_class_loading(decl)?;
        self.drop_placeholder_duplicate(decl, at);
        Ok(())
    }

    /// `zend_class_redeclaration_error(E_COMPILE_ERROR, ...)`: names the
    /// class already declared under the name of `decl` (its kind and
    /// spelling).
    #[cold]
    #[inline(never)]
    fn class_redeclared(&mut self, decl: &ClassDecl) -> Throw {
        if let Some(old) = self.classes.get(&decl.lc_name) {
            let msg = class_redeclaration_message(&old.name, old);
            let (file, _) = self.current_location();
            self.report_compile_error(&msg, &file, decl.line_start, false);
        }
        Throw::Fatal
    }

    /// The rest of [`Vm::declare_class`], once the dependencies are there:
    /// the class of a kept link with something to run or to look up, else
    /// linked.
    #[inline(never)]
    fn declare_class_linking(
        &mut self,
        decl: &Rc<ClassDecl>,
        is_anon: bool,
        mut guard: Option<LinkingGuard>,
    ) -> VmResult<Rc<Class>> {
        let key = Rc::as_ptr(decl) as usize;
        let lc = &decl.lc_name;
        let (cls, recorded, declared) = match self.reuse_linked_class(decl, &mut guard)? {
            Some((cls, recorded)) => {
                drop(guard);
                (cls, recorded, false)
            }
            None => {
                let (cls, recorded) = self.link_class_cached(decl, is_anon, guard)?;
                // (Already declared if it waited for variance dependencies.)
                let declared = self.classes.get(&lc).is_some_and(|c| Rc::ptr_eq(c, &cls));
                (cls, recorded, declared)
            }
        };
        self.bound_decls.insert(key, cls.clone());
        if !declared {
            self.register_class(cls.clone());
        }
        if let Some(e) = decl.kept.entry().filter(|e| Rc::ptr_eq(&e.cls, &cls)) {
            self.classes.mark_kept(e.number);
        }
        self.observer_declared(lc, true);
        // `zend_emit_recorded_errors`: warnings raised while linking are
        // emitted once the class is declared (an exception thrown by an
        // error handler then leaves the class declared).
        for (level, msg, l) in recorded {
            self.error_at(level, &msg, &decl.filename, l)?;
        }
        Ok(cls)
    }

    /// `ZEND_DECLARE_CLASS`: binds a class declaration statement. An
    /// early-bound (hoisted) declaration is consumed by its first
    /// execution; executing the statement again (a declaration inside a
    /// function called twice, or in a loop) redeclares the class, as the
    /// runtime-definition key is gone (`do_bind_class`, `Zend/zend_compile.c`).
    #[inline]
    pub(crate) fn declare_class_stmt(&mut self, decl: &Rc<ClassDecl>) -> VmResult<()> {
        if self
            .bound_decls
            .remove(&(Rc::as_ptr(decl) as usize))
            .is_some()
        {
            return Ok(());
        }
        self.declare_class_late(decl)
    }

    /// [`Vm::declare_class_stmt`] of a class not bound before its file ran.
    #[inline(never)]
    fn declare_class_late(&mut self, decl: &Rc<ClassDecl>) -> VmResult<()> {
        // `preload_remove_declares`: a preloaded declaration is gone.
        if self.is_preloaded_class(decl) {
            return Ok(());
        }
        let key = Rc::as_ptr(decl) as usize;
        let placed = take_order_placeholder(key);
        if !self.hand_out_kept(decl, false) {
            self.declare_class_loading(decl)?;
        }
        if let Some(at) = placed {
            self.drop_placeholder_duplicate(decl, at);
        }
        Ok(())
    }

    /// `ZEND_DECLARE_ANON_CLASS`: the class of a `new class` expression,
    /// linked by its first execution unless its file linked it already
    /// ([`Vm::link_unbound_anon_classes`]). php-src put it in the class
    /// table when its file was compiled, so a class linked here keeps the
    /// place in the declaration order its file gave it, like a hoisted
    /// class bound by its statement.
    pub(crate) fn declare_anon_class(&mut self, decl: &Rc<ClassDecl>) -> VmResult<Rc<Class>> {
        let key = Rc::as_ptr(decl) as usize;
        if let Some(c) = self.bound_decls.get(&key) {
            return Ok(c.clone());
        }
        let placed = take_order_placeholder(key);
        let cls = self.declare_class(decl, true)?;
        if let Some(at) = placed {
            self.drop_placeholder_duplicate(decl, at);
        }
        Ok(cls)
    }

    /// A hoisted class bound by its statement keeps the place in the
    /// declaration order its file gave it ([`Vm::order_hoisted_classes`]):
    /// the name [`Vm::register_class`] just appended goes again when the
    /// placeholder is still there before it, which was put at `at`.
    fn drop_placeholder_duplicate(&mut self, decl: &ClassDecl, at: usize) {
        // (Both are the declaration's own string: seen without reading it,
        // or the names between them.)
        let own = |n: Option<&ZStr>| n.is_some_and(|n| ZStr::ptr_eq(n, &decl.lc_name));
        if at + 1 < self.class_order.len()
            && own(self.class_order.last())
            && own(self.class_order.get(at))
        {
            self.class_order.pop();
        } else {
            self.drop_duplicate_by_name(&decl.name);
        }
    }

    /// [`Vm::drop_placeholder_duplicate`] when the placeholder has moved.
    #[cold]
    #[inline(never)]
    fn drop_duplicate_by_name(&mut self, name: &ZStr) {
        let n = self.class_order.len();
        if n < 2
            || !self.class_order[n - 1]
                .as_bytes()
                .eq_ignore_ascii_case(name.as_bytes())
        {
            return;
        }
        let earlier = self.class_order[..n - 1]
            .iter()
            .rev()
            .any(|c| c.as_bytes().eq_ignore_ascii_case(name.as_bytes()));
        if earlier {
            self.class_order.pop();
        }
    }

    /// Registers a linked class.
    pub(crate) fn register_class(&mut self, cls: Rc<Class>) {
        let lc = cls.lc_name.clone();
        self.class_order.push(lc.clone());
        if cls.flags & crate::class::cflags::INTERNAL != 0 {
            self.internal_class_gen += 1;
        }
        if self.classes.insert(lc.clone(), cls).is_none() {
            crate::builtins::info::note_new_class(&lc);
        }
    }

    /// Whether all dependencies of a declaration are available (for early
    /// binding).
    pub(crate) fn can_early_bind(&self, decl: &ClassDecl) -> bool {
        let has = |n: &ZStr| self.find_class_named(n).is_some();
        decl.parent.as_ref().is_none_or(has)
            && decl.interfaces.iter().all(has)
            && decl.traits.iter().all(has)
            && !self.has_unresolved_variance(decl)
    }

    /// [`hook_variance_unresolved`], with the classes declared now.
    fn hook_variance_unresolved(
        &self,
        ty: &crate::types::TypeDecl,
        value: &crate::types::TypeDecl,
        own: &[u8],
    ) -> bool {
        hook_variance_unresolved(ty, value, own, |n| self.find_class_named(n).is_some())
    }

    fn has_unresolved_constant_variance(&self, decl: &ClassDecl, own: &[u8]) -> bool {
        for constant in &decl.consts {
            let overridden = decl
                .parent
                .iter()
                .chain(decl.interfaces.iter())
                .any(|base| {
                    self.find_class_named(base).is_some_and(|class| {
                        class
                            .find_const(&constant.name)
                            .is_some_and(|proto| proto.ty.is_some())
                    })
                });
            if overridden {
                if let Some(ty) = &constant.ty {
                    if ty
                        .classes
                        .iter()
                        .chain(ty.intersections.iter().flatten())
                        .any(|name| {
                            !matches!(name.as_bytes(), b"self" | b"parent" | b"static")
                                && !name.eq_ignore_ascii_case(own)
                                && self.find_class_named(name).is_none()
                        })
                    {
                        return true;
                    }
                }
            }
        }
        false
    }

    /// `zend_try_early_bind` gives up when a method signature check against
    /// the parent is `INHERITANCE_UNRESOLVED`: approximated as an overriding
    /// method whose signature differs from the parent's in a class name
    /// that is not declared yet. The class is then declared when its
    /// statement runs, where the check can report the error.
    fn has_unresolved_variance(&self, decl: &ClassDecl) -> bool {
        // (The signatures compared in place: no name is copied.)
        fn sig_iter<'a>(
            params: &'a [crate::opcode::ParamInfo],
            ret: Option<&'a crate::types::TypeDecl>,
        ) -> impl Iterator<Item = &'a ZStr> + Clone {
            params
                .iter()
                .filter_map(|p| p.ty.as_ref())
                .chain(ret)
                .flat_map(|t| t.classes.iter().chain(t.intersections.iter().flatten()))
        }
        fn names_ci<'a>(mut names: impl Iterator<Item = &'a ZStr>, n: &ZStr) -> bool {
            names.any(|o| o.as_bytes().eq_ignore_ascii_case(n.as_bytes()))
        }
        // A class of its own, as most are: nothing to compare with.
        if decl.parent.is_none()
            && decl.interfaces.is_empty()
            && decl.props.iter().all(|p| p.hooks.is_none())
        {
            return false;
        }
        let own = decl.lc_name.as_bytes();
        if self.has_unresolved_constant_variance(decl, own) {
            return true;
        }
        for prop in &decl.props {
            let value = prop
                .hooks
                .as_ref()
                .and_then(|hooks| hooks.set.as_ref())
                .and_then(|setter| setter.params.first())
                .and_then(|p| p.ty.as_ref());
            if let (Some(value), Some(ty)) = (value, prop.ty.as_ref()) {
                if self.hook_variance_unresolved(ty, value, own) {
                    return true;
                }
            }
        }
        let Some(parent) = decl.parent.as_ref().and_then(|p| self.find_class_named(p)) else {
            return false;
        };
        for prop in &decl.props {
            let Some(proto) = parent
                .prop_map
                .get(&prop.name)
                .filter(|p| p.visibility() != flags::PRIVATE)
            else {
                continue;
            };
            let required = prop
                .ty
                .iter()
                .chain(proto.ty.iter())
                .flat_map(|ty| ty.classes.iter().chain(ty.intersections.iter().flatten()));
            if required
                .filter(|name| {
                    !matches!(name.as_bytes(), b"self" | b"parent" | b"static")
                        && !name.eq_ignore_ascii_case(own)
                })
                .any(|name| self.find_class_named(name).is_none())
            {
                return true;
            }
        }
        let special = |n: &[u8]| {
            [&b"self"[..], b"parent", b"static"]
                .iter()
                .any(|k| n.eq_ignore_ascii_case(k))
        };
        decl.methods.iter().any(|md| {
            // The table's key, made when the method was compiled: one
            // lookup with its cached hash.
            let Some(pm) = parent.methods.get(&md.lc_name) else {
                return false;
            };
            if pm.visibility() == flags::PRIVATE {
                return false;
            }
            // A non-abstract parent constructor is not signature-checked.
            if md.name.eq_ignore_ascii_case(b"__construct") && !pm.is_abstract() {
                return false;
            }
            let a = sig_iter(&md.func.params, md.func.return_type.as_deref());
            // An internal parent's arginfo types count too (GH-13680:
            // `DateTime::createFromFormat()` overridden with an undeclared
            // return class).
            let b = match &pm.func {
                Func::User(pf) => sig_iter(&pf.params, pf.return_type.as_deref()),
                Func::Builtin(pb) => sig_iter(&pb.params, pb.return_type.as_ref()),
            };
            let missing = |n: &ZStr, other: bool| {
                !other
                    && !special(n.as_bytes())
                    && !n.as_bytes().eq_ignore_ascii_case(own)
                    && self.find_class_named(n).is_none()
            };
            a.clone().any(|n| missing(n, names_ci(b.clone(), n)))
                || b.clone().any(|n| missing(n, names_ci(a.clone(), n)))
        })
    }

    /// `zend_traits_init_trait_structures`: resolves the traits named by
    /// `insteadof` and `as` rules (without autoloading) and validates them.
    #[allow(clippy::too_many_lines)]
    fn init_trait_structures(
        &self,
        decl: &ClassDecl,
        traits: &[Rc<Class>],
    ) -> Result<TraitRules, String> {
        let find = |n: &ZStr| -> Result<usize, String> {
            let Some(t) = self.find_class_named(n).filter(|c| c.linked.get()) else {
                return Err(format!("Could not find trait {n}"));
            };
            // `zend_check_trait_usage`.
            if !t.is_trait() {
                return Err(format!(
                    "Class {} is not a trait, Only traits may be used in 'as' and 'insteadof' statements",
                    t.name
                ));
            }
            traits
                .iter()
                .position(|x| Rc::ptr_eq(x, &t))
                .ok_or_else(|| format!("Required Trait {} wasn't added to {}", t.name, decl.name))
        };
        let mut out = TraitRules {
            excluded: Vec::new(),
            alias_trait: vec![None; decl.trait_rules.len()],
        };
        for r in &decl.trait_rules {
            let TraitRule::Precedence {
                trait_name,
                method,
                insteadof,
            } = r
            else {
                continue;
            };
            let ti = find(trait_name)?;
            let lc = method.to_ascii_lowercase();
            if !traits[ti].methods.contains_key(&lc) {
                return Err(format!(
                    "A precedence rule was defined for {}::{method} but this method does not exist",
                    traits[ti].name
                ));
            }
            for ex in insteadof {
                let ei = find(ex)?;
                if out.excluded.contains(&(ei, lc.clone())) {
                    return Err(format!(
                        "Failed to evaluate a trait precedence ({method}). Method of trait {} was defined to be excluded multiple times",
                        traits[ei].name
                    ));
                }
                out.excluded.push((ei, lc.clone()));
                if ei == ti {
                    let t = &traits[ti].name;
                    return Err(format!(
                        "Inconsistent insteadof definition. The method {method} is to be used from {t}, but {t} is also on the exclude list"
                    ));
                }
            }
        }
        for (i, r) in decl.trait_rules.iter().enumerate() {
            let TraitRule::Alias {
                trait_name,
                method,
                alias,
                ..
            } = r
            else {
                continue;
            };
            let lc = method.to_ascii_lowercase();
            if let Some(tn) = trait_name {
                let ti = find(tn)?;
                if !traits[ti].methods.contains_key(&lc) {
                    return Err(format!(
                        "An alias was defined for {}::{method} but this method does not exist",
                        traits[ti].name
                    ));
                }
                out.alias_trait[i] = Some(ti);
                continue;
            }
            let mut found: Option<usize> = None;
            for (j, t) in traits.iter().enumerate() {
                if !t.methods.contains_key(&lc) {
                    continue;
                }
                if let Some(f) = found {
                    let (a, b) = (&traits[f].name, &t.name);
                    return Err(format!(
                        "An alias was defined for method {method}(), which exists in both {a} and {b}. Use {a}::{method} or {b}::{method} to resolve the ambiguity"
                    ));
                }
                found = Some(j);
            }
            if found.is_none() {
                return Err(match alias {
                    Some(a) => format!(
                        "An alias ({a}) was defined for method {method}(), but this method does not exist"
                    ),
                    None => format!(
                        "The modifiers of the trait method {method}() are changed, but this method does not exist. Error"
                    ),
                });
            }
            out.alias_trait[i] = found;
        }
        Ok(out)
    }

    /// `do_inheritance_check_on_method` (with `ZEND_INHERITANCE_CHECK_PROTO`
    /// but no visibility check) of the method satisfying an abstract trait
    /// method: the final/static errors (message, file, line), else the
    /// signature check to perform.
    fn check_trait_abstract(
        cls: &Rc<Class>,
        c: &TraitAbstractCheck,
    ) -> Result<crate::variance::Obligation, (String, ZStr, u32)> {
        let (child, proto) = (&c.child, &c.proto);
        // `fixup_trait_scope`: `self` in trait methods is the using class.
        let child_scope =
            if c.child_trait.is_some() || Weak::ptr_eq(&child.scope, &Rc::downgrade(cls)) {
                cls.clone()
            } else {
                child.scope()
            };
        let child_name = c
            .child_trait
            .clone()
            .unwrap_or_else(|| object::display_name(&child_scope.name));
        let proto_name = object::display_name(&proto.scope().name);
        let (file, line) = match &child.func {
            Func::User(u) => (u.code.filename.clone(), u.line_start),
            Func::Builtin(_) => (ZStr::from("Unknown"), 0),
        };
        if proto.flags & flags::FINAL != 0 {
            return Err((
                format!(
                    "Cannot override final method {proto_name}::{}()",
                    child.name
                ),
                file,
                line,
            ));
        }
        if child.is_static() != proto.is_static() {
            let msg = if child.is_static() {
                format!(
                    "Cannot make non static method {proto_name}::{}() static in class {child_name}",
                    child.name
                )
            } else {
                format!(
                    "Cannot make static method {proto_name}::{}() non static in class {child_name}",
                    child.name
                )
            };
            return Err((msg, file, line));
        }
        Ok(crate::variance::Obligation {
            child: child.clone(),
            child_name: Some(child_name),
            child_scope,
            proto: proto.clone(),
            proto_name: Some(proto_name),
            proto_scope: cls.clone(),
        })
    }

    /// `load_delayed_classes`: autoloads the classes that pending variance
    /// checks need (nested linking may take some of them first).
    fn load_delayed_classes(&mut self, ce_name: &ZStr) -> VmResult<()> {
        loop {
            let next = LINK_STATE.with(|st| {
                let mut st = st.borrow_mut();
                (!st.delayed.is_empty()).then(|| st.delayed.remove(0))
            });
            let Some(n) = next else {
                return Ok(());
            };
            if self.find_class_named(&n).is_none() && unlinked_decl(n.as_bytes()).is_none() {
                match self.lookup_class(&n) {
                    Ok(_) => {}
                    Err(Throw::Exception(e)) => {
                        // `zend_exception_uncaught_error`: the class cannot
                        // be unlinked any more.
                        let message = self.to_zstr(&Value::Object(e))?;
                        return Err(self.fatal(&format!(
                            "During inheritance of {ce_name}, while autoloading {n}: Uncaught {message}"
                        )));
                    }
                    Err(t) => return Err(t),
                }
            }
        }
    }

    /// `resolve_delayed_variance_obligations`: the dependencies are
    /// resolved first, then the pending checks must succeed now.
    /// Deprecations go to `recorded` (or are raised right away).
    fn resolve_pending(
        &mut self,
        cls: &Rc<Class>,
        recorded: Option<&RecordedErrors>,
    ) -> VmResult<()> {
        let Some(p) = LINK_STATE.with(|st| {
            let mut st = st.borrow_mut();
            let i = st.pending.iter().position(|p| Rc::ptr_eq(&p.cls, cls))?;
            Some(st.pending.remove(i))
        }) else {
            return Ok(());
        };
        for d in &p.deps {
            if is_pending(d) {
                self.resolve_pending(d, None)?;
            }
        }
        for ob in &p.obligations {
            let mut unresolved = Vec::new();
            let st = ob.check(self, cls, &mut unresolved);
            match ob.message(st, unresolved.first()) {
                None => {}
                Some((m, file, l)) if st == crate::variance::Status::Warning => match recorded {
                    Some(r) => r.push((crate::errors::level::DEPRECATED, m, l)),
                    None => self.error_at(crate::errors::level::DEPRECATED, &m, &file, l)?,
                },
                Some((m, file, l)) => {
                    self.report_fatal(&m, &file, l);
                    return Err(Throw::Fatal);
                }
            }
        }
        for ob in &p.constants {
            let mut unresolved = Vec::new();
            if ob.check(self, cls, &mut unresolved) != crate::variance::Status::Ok {
                let (message, file, line) = ob.message();
                self.report_fatal(&message, &file, line);
                return Err(Throw::Fatal);
            }
        }
        for ob in &p.properties {
            let mut unresolved = Vec::new();
            if ob.check(self, cls, &mut unresolved) != crate::variance::Status::Ok {
                let (message, file, line) = ob.message();
                self.report_fatal(&message, &file, line);
                return Err(Throw::Fatal);
            }
        }
        Ok(())
    }

    /// A link-time fatal at `line` of the class being linked: like php-src
    /// (`CG(compiled_filename)` / the class's `info.user.filename`), the file
    /// is the declaring file, not the running frame's, which differs when
    /// the class is bound while its includer is still executing (a relative
    /// `require_once`).
    #[cold]
    fn fatal_at(&mut self, msg: &str, line: u32) -> Throw {
        let linking = LINK_STATE.with(|st| st.borrow().linking.last().map(|d| d.filename.clone()));
        let file = match linking {
            Some(f) if !f.is_empty() => f,
            _ => self.current_location().0,
        };
        self.report_fatal(msg, &file, line);
        Throw::Fatal
    }

    /// A hierarchy dependency cannot fail gracefully once variance used the unlinked class.
    fn lookup_class_for_inheritance(
        &mut self,
        name: &ZStr,
        decl: &Rc<ClassDecl>,
    ) -> VmResult<Option<Rc<Class>>> {
        match self.lookup_class(name) {
            Err(Throw::Exception(e))
                if LINK_STATE.with(|st| {
                    st.borrow()
                        .unlinked_uses
                        .iter()
                        .any(|d| Rc::ptr_eq(d, decl))
                }) =>
            {
                let message = self.to_zstr(&Value::Object(e))?;
                Err(self.fatal(&format!(
                    "During inheritance of {} with variance dependencies: Uncaught {message}",
                    decl.name
                )))
            }
            result => result,
        }
    }

    /// Whether the parent, traits and interfaces a declaration names are
    /// all loaded: its dependency fetch then autoloads nothing.
    fn link_dependencies_loaded(&self, decl: &ClassDecl) -> bool {
        let marked = Self::usual_link(decl).is_some();
        decl.dependencies().enumerate().all(|(i, n)| {
            if marked {
                self.dependency_marked(decl, i)
            } else {
                self.find_class_named(n).is_some()
            }
        })
    }

    /// The kept link of `decl` when the marks of the class table tell which
    /// of its dependencies are declared. (A lookup not made would be
    /// missing from a record.)
    #[inline]
    fn usual_link(decl: &ClassDecl) -> Option<&LinkedEntry> {
        let e = decl.kept.entry()?;
        (e.usual.get() && !LOGGING.with(Cell::get)).then_some(e)
    }

    /// Whether the dependency `i` of `decl` ([`ClassDecl::dependencies`])
    /// is known to be declared, the class its kept link was made with, by
    /// its mark alone: neither the name nor the class is read.
    #[inline]
    fn dependency_marked(&self, decl: &ClassDecl, i: usize) -> bool {
        Self::usual_link(decl).is_some_and(|e| {
            let number = e.direct_dep(i);
            self.classes.all_kept_here(number.into_iter())
        })
    }

    /// The dependency fetch that opens `zend_do_link_class`
    /// (`Zend/zend_inheritance.c`): the parent, then each trait, then each
    /// interface, autoloaded if need be, before the inheritance cache is
    /// asked and before anything is linked. A link then runs no loader, and
    /// a kept link is reused for the classes these names resolve to. A
    /// missing dependency, a trait that is not one and a deprecated trait
    /// are reported here, where C's fetch reports them.
    fn fetch_link_dependencies(&mut self, decl: &Rc<ClassDecl>) -> VmResult<()> {
        // (A dependency that is marked needs none of the checks: they were
        // made when the class was linked with it.)
        if let Some(p) = &decl.parent {
            if !self.dependency_marked(decl, 0)
                && self.lookup_class_for_inheritance(p, decl)?.is_none()
            {
                let kind = if decl.kind == ClassKind::Interface {
                    "Interface"
                } else {
                    "Class"
                };
                return Err(self.missing_dependency(kind, p));
            }
        }
        let first = usize::from(decl.parent.is_some());
        for (i, tn) in (first..).zip(&decl.traits) {
            if self.dependency_marked(decl, i) {
                continue;
            }
            let Some(tc) = self.lookup_class(tn)? else {
                return Err(self.missing_dependency("Trait", tn));
            };
            if !tc.is_trait() {
                return Err(self.not_a_trait(decl, &tc));
            }
            if tc
                .attributes
                .iter()
                .any(|a| a.name.eq_ignore_ascii_case(b"Deprecated"))
            {
                self.report_deprecated_trait(decl, &tc)?;
            }
        }
        for (i, iname) in (first + decl.traits.len()..).zip(&decl.interfaces) {
            if !self.dependency_marked(decl, i)
                && self.lookup_class_for_inheritance(iname, decl)?.is_none()
            {
                return Err(self.missing_dependency("Interface", iname));
            }
        }
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn missing_dependency(&mut self, kind: &str, name: &ZStr) -> Throw {
        self.make_throw(
            "Error",
            &format!("{kind} \"{}\" not found", name.to_string_lossy()),
        )
    }

    #[cold]
    #[inline(never)]
    fn not_a_trait(&mut self, decl: &ClassDecl, used: &Class) -> Throw {
        self.make_throw(
            "Error",
            &format!(
                "{} cannot use {} - it is not a trait",
                object::display_name(&decl.name),
                used.name
            ),
        )
    }

    /// `zend_use_of_deprecated_trait`, on every link: the inheritance cache
    /// is asked after it.
    #[cold]
    #[inline(never)]
    fn report_deprecated_trait(&mut self, decl: &ClassDecl, tc: &Rc<Class>) -> VmResult<()> {
        let suffix = self.deprecation_suffix(&tc.attributes, Some(tc))?;
        let code = if tc.flags & cflags::INTERNAL != 0 {
            crate::errors::level::DEPRECATED
        } else {
            crate::errors::level::USER_DEPRECATED
        };
        let mut msg = php_runtime::message::bytes(&format!(
            "Trait {} used by {} is deprecated",
            tc.name,
            object::display_name(&decl.name)
        ))
        .into_owned();
        msg.extend_from_slice(&suffix);
        self.error_bytes(code, &msg)
    }

    #[allow(clippy::too_many_lines)]
    /// Links a class; also returns the warnings recorded while linking
    /// (level, message, line), to be emitted after the class is declared.
    fn link_class(
        &mut self,
        decl: &Rc<ClassDecl>,
        is_anon: bool,
        guard: Option<LinkingGuard>,
    ) -> VmResult<(Rc<Class>, Recorded)> {
        // While it is linked, the class is visible (unlinked) to the
        // variance checks of the classes its dependencies declare (the
        // guard of the dependency fetch, when it needed one).
        let guard = guard.unwrap_or_else(|| LinkingGuard::enter(decl));
        // Nearly linked parent / interfaces (`add_dependency_obligation`).
        let mut deps: Vec<Rc<Class>> = Vec::new();
        let name = decl.name.clone();
        let display = object::display_name(&name);
        // Messages formatted with `%pS` print the whole name, including the
        // NUL-separated suffix of an anonymous class.
        let full = name.to_string_lossy();
        let line = decl.line_start;
        // Parent.
        let parent = match &decl.parent {
            Some(p) => {
                let Some(pc) = self.lookup_class_for_inheritance(p, decl)? else {
                    let kind = if decl.kind == ClassKind::Interface {
                        "Interface"
                    } else {
                        "Class"
                    };
                    return Err(self.make_throw(
                        "Error",
                        &format!("{kind} \"{}\" not found", p.to_string_lossy()),
                    ));
                };
                if pc.is_interface() && decl.kind == ClassKind::Class {
                    return Err(self.fatal_at(
                        &format!("Class {full} cannot extend interface {}", pc.name),
                        line,
                    ));
                }
                if pc.is_trait() {
                    return Err(self.fatal_at(
                        &format!("Class {full} cannot extend trait {}", pc.name),
                        line,
                    ));
                }
                if pc.flags & cflags::FINAL != 0 {
                    let what = if pc.is_enum() { "enum" } else { "final class" };
                    return Err(self.fatal_at(
                        &format!("Class {full} cannot extend {what} {}", pc.name),
                        line,
                    ));
                }
                if pc.flags & cflags::READONLY != decl.flags & cflags::READONLY {
                    let (a, b) = if decl.flags & cflags::READONLY != 0 {
                        ("Readonly class", "non-readonly class")
                    } else {
                        ("Non-readonly class", "readonly class")
                    };
                    return Err(
                        self.fatal_at(&format!("{a} {full} cannot extend {b} {}", pc.name), line)
                    );
                }
                if is_pending(&pc) {
                    deps.push(pc.clone());
                }
                Some(pc)
            }
            None => None,
        };
        // Interfaces (for interfaces: parents), in `ce->interfaces` order:
        // the parent's, then the ones the declaration names, then the ones
        // those extend (`zend_do_implement_interfaces`).
        let mut interfaces: Vec<Rc<Class>> = Vec::new();
        let mut direct_ifaces: Vec<Rc<Class>> = Vec::new();
        if let Some(p) = &parent {
            interfaces.extend(p.interfaces.iter().cloned());
        }
        let nparent = interfaces.len();
        // The names the compiler gives the class: the declared ones, an
        // enum's (`zend_enum_add_interfaces`), then Stringable for a
        // `__toString()` (`add_stringable_interface`).
        let mut iface_names = decl.interfaces.clone();
        if decl.kind == ClassKind::Enum {
            iface_names.push(ZStr::from("UnitEnum"));
            if decl.backing.is_some() {
                iface_names.push(ZStr::from("BackedEnum"));
            }
        }
        if decl
            .methods
            .iter()
            .any(|m| m.name.eq_ignore_ascii_case(b"__tostring"))
            && !iface_names
                .iter()
                .any(|i| i.eq_ignore_ascii_case(b"Stringable"))
            && decl.kind != ClassKind::Trait
        {
            iface_names.push(ZStr::from("Stringable"));
        }
        for iname in &iface_names {
            let Some(ic) = self.lookup_class_for_inheritance(iname, decl)? else {
                return Err(self.make_throw(
                    "Error",
                    &format!("Interface \"{}\" not found", iname.to_string_lossy()),
                ));
            };
            if !ic.is_interface() {
                if decl.kind == ClassKind::Interface {
                    return Err(self.fatal_at(
                        &format!(
                            "{display} cannot implement {} - it is not an interface",
                            ic.name
                        ),
                        line,
                    ));
                }
                return Err(self.fatal_at(
                    &format!(
                        "{display} cannot implement {} - it is not an interface",
                        ic.name
                    ),
                    line,
                ));
            }
            if decl.kind == ClassKind::Class
                && (ic.lc_name.as_bytes() == b"unitenum" || ic.lc_name.as_bytes() == b"backedenum")
            {
                // `do_interface_implementation` implements the parent
                // interfaces (UnitEnum of BackedEnum) before the interface.
                let first = ic
                    .interfaces
                    .iter()
                    .find(|i| i.lc_name.as_bytes() == b"unitenum")
                    .unwrap_or(&ic);
                return Err(self.fatal_at(
                    &format!(
                        "Non-enum class {display} cannot implement interface {}",
                        first.name
                    ),
                    line,
                ));
            }
            if direct_ifaces.iter().any(|x| Rc::ptr_eq(x, &ic)) {
                // `zend_do_implement_interfaces`: the same interface named
                // twice (e.g. through a `class_alias()`).
                return Err(dup_interface_error(self, decl.kind, &full, &ic.name, line));
            }
            if is_pending(&ic) {
                deps.push(ic.clone());
            }
            direct_ifaces.push(ic.clone());
            // (One the parent implements is skipped.)
            if !interfaces.iter().any(|x| Rc::ptr_eq(x, &ic)) {
                interfaces.push(ic.clone());
            }
        }
        // `zend_do_implement_interfaces`: the hooks of the parent's
        // interfaces run first; then each named interface takes the ones it
        // extends, appended in reverse (`zend_do_inherit_interfaces`), whose
        // hooks run before its own checks and hook.
        let mut iface_steps: Vec<IfaceStep> = (0..nparent).map(IfaceStep::Hook).collect();
        if iface_names.is_empty() {
            // `zend_do_inherit_interfaces(ce, parent)`: the parent's, in
            // reverse.
            interfaces.reverse();
        } else {
            let ndirect = interfaces.len();
            for k in nparent..ndirect {
                let ce_num = interfaces.len();
                let iface = interfaces[k].clone();
                for sub in iface.interfaces.iter().rev() {
                    if !interfaces[..ce_num].iter().any(|x| Rc::ptr_eq(x, sub)) {
                        iface_steps.push(IfaceStep::Hook(interfaces.len()));
                        interfaces.push(sub.clone());
                    }
                }
                iface_steps.push(IfaceStep::Checks(k + 1));
                iface_steps.push(IfaceStep::Hook(k));
            }
        }
        // Traversable must be implemented via Iterator or IteratorAggregate.
        // (`zend_implement_traversable`: an abstract class may implement
        // Traversable alone; the error is an E_CORE_ERROR without location.)
        if matches!(decl.kind, ClassKind::Class | ClassKind::Enum)
            && decl.flags & cflags::EXPLICIT_ABSTRACT == 0
            && interfaces
                .iter()
                .any(|i| i.lc_name.as_bytes() == b"traversable")
            && !interfaces
                .iter()
                .any(|i| matches!(i.lc_name.as_bytes(), b"iterator" | b"iteratoraggregate"))
            && parent
                .as_ref()
                .is_none_or(|p| p.flags & cflags::INTERNAL == 0)
        {
            // `zend_get_object_type_uc`.
            let what = if decl.kind == ClassKind::Enum {
                "Enum"
            } else {
                "Class"
            };
            self.report_fatal(
                &format!(
                    "{what} {display} must implement interface Traversable as part of either Iterator or IteratorAggregate"
                ),
                &ZStr::from("Unknown"),
                0,
            );
            return Err(Throw::Fatal);
        }
        // `zend_implement_aggregate` / `zend_implement_iterator`: a class
        // (not an interface) may not be both an Iterator and an
        // IteratorAggregate, whichever one it implements first.
        if decl.kind != ClassKind::Interface
            && interfaces
                .iter()
                .any(|i| i.lc_name.as_bytes() == b"iterator")
            && interfaces
                .iter()
                .any(|i| i.lc_name.as_bytes() == b"iteratoraggregate")
        {
            return Err(self.fatal_at(
                &format!(
                    "Class {full} cannot implement both Iterator and IteratorAggregate at the same time"
                ),
                line,
            ));
        }
        // `zend_implement_backed_enum`: BackedEnum (named directly or
        // through another interface) needs a backed enum.
        if decl.kind == ClassKind::Enum && decl.backing.is_none() {
            if let Some(ic) = interfaces
                .iter()
                .find(|i| i.lc_name.as_bytes() == b"backedenum")
            {
                return Err(self.fatal_at(
                    &format!(
                        "Non-backed enum {display} cannot implement interface {}",
                        ic.name
                    ),
                    line,
                ));
            }
        }
        // An enum-only interface reached through another interface
        // (`zend_implement_unit_enum` runs for every implemented interface).
        if decl.kind == ClassKind::Class {
            if let Some(ic) = interfaces
                .iter()
                .find(|i| matches!(i.lc_name.as_bytes(), b"unitenum" | b"backedenum"))
            {
                return Err(self.fatal_at(
                    &format!(
                        "Non-enum class {display} cannot implement interface {}",
                        ic.name
                    ),
                    line,
                ));
            }
        }
        // Traits.
        let mut traits = Vec::new();
        for tn in &decl.traits {
            let Some(tc) = self.lookup_class(tn)? else {
                return Err(self.make_throw(
                    "Error",
                    &format!("Trait \"{}\" not found", tn.to_string_lossy()),
                ));
            };
            if !tc.is_trait() {
                return Err(self.make_throw(
                    "Error",
                    &format!("{display} cannot use {} - it is not a trait", tc.name),
                ));
            }
            // (A deprecated trait was reported by the dependency fetch.)
            // `zend_do_link_class` skips duplicated trait uses.
            if !traits.iter().any(|t: &Rc<Class>| Rc::ptr_eq(t, &tc)) {
                traits.push(tc);
            }
        }
        // `zend_do_bind_traits`: a `__toString()` imported from a trait
        // implements Stringable as well, appended after the other
        // interfaces (bug #81582).
        if decl.kind == ClassKind::Class
            && !interfaces
                .iter()
                .any(|i| i.lc_name.as_bytes() == b"stringable")
        {
            let lc = ZStr::from("__tostring");
            if traits.iter().any(|t| t.methods.contains_key(&lc)) {
                if let Some(sc) = self.find_class(b"stringable") {
                    interfaces.push(sc);
                }
            }
        }
        let trait_rules = if traits.is_empty() {
            TraitRules::default()
        } else {
            match self.init_trait_structures(decl, &traits) {
                Ok(r) => r,
                Err(e) => return Err(self.fatal_at(&e, line)),
            }
        };
        let mut cflag = decl.flags;
        if let Some(p) = &parent {
            if p.flags & cflags::ALLOW_DYNAMIC != 0 {
                cflag |= cflags::ALLOW_DYNAMIC;
            }
        }
        let decl_c = decl.clone();
        let parent_c = parent.clone();
        let traits_c = traits.clone();
        let mut err: Option<String> = None;
        let mut link_out = LinkOut::default();
        let interfaces_c = interfaces.clone();
        let cls = Rc::new_cyclic(|weak: &Weak<Class>| {
            build_class(
                &decl_c,
                weak,
                parent_c,
                interfaces_c,
                &direct_ifaces,
                traits_c,
                &trait_rules,
                cflag,
                is_anon,
                &mut err,
                &mut link_out,
            )
        });
        self.class_made(&cls);
        if let Some(e) = err {
            return Err(self.fatal_at(&e, line));
        }
        let recorded = RecordedErrors::begin(
            decl.filename.clone(),
            link_out
                .warnings
                .iter()
                .map(|w| (crate::errors::level::COMPILE_WARNING, w.clone(), line))
                .collect(),
        );
        if !link_out.value_checks.is_empty() {
            LINK_IMPURE.with(|i| i.set(true));
        }
        for (a, b, msg) in &link_out.value_checks {
            // A failed evaluation makes the values incompatible.
            let mut eval = |e: &ConstExpr| match self.eval_const_expr(e, Some(&cls)) {
                Ok(v) => Ok(Some(v)),
                Err(Throw::Exception(_)) => Ok(None),
                Err(t) => Err(t),
            };
            let identical = match (eval(a)?, eval(b)?) {
                (Some(x), Some(y)) => php_runtime::ops::is_identical(&x, &y).unwrap_or(false),
                _ => false,
            };
            if !identical {
                return Err(self.fatal_at(msg, line));
            }
        }
        // Inheritance checks for overridden methods.
        if let Some((e, l)) = check_method_inheritance(&cls) {
            return Err(self.fatal_at(&e, l));
        }
        let mut cc = crate::variance::ClassCheck::default();
        for c in &link_out.trait_checks {
            match Self::check_trait_abstract(&cls, c) {
                Ok(ob) => {
                    if cc.record(self, &cls, ob) {
                        break;
                    }
                }
                Err((e, file, l)) => {
                    self.report_fatal(&e, &file, l);
                    return Err(Throw::Fatal);
                }
            }
        }
        if cc.error.is_none() {
            crate::variance::check_class(self, &cls, &mut cc);
        }
        // The checks' deprecations and the interface hooks, in the order
        // `zend_do_link_class` runs them: the parent's checks, then the
        // interfaces' steps (`iface_steps`). The deprecations of the
        // checks before a failing one are emitted ahead of its fatal error;
        // the hooks run while binding the interfaces, before
        // `zend_verify_abstract_class` (not for an interface extending
        // them), and what they report is recorded with the class
        // ([`Vm::link_error`]).
        let mut warnings = std::mem::take(&mut cc.warnings).into_iter().peekable();
        let mut error = cc.error.take();
        let steps = std::iter::once(IfaceStep::Checks(0))
            .chain(iface_steps)
            .chain(std::iter::once(IfaceStep::Checks(usize::MAX)));
        for step in steps {
            match step {
                IfaceStep::Checks(stage) => {
                    while let Some((w, l, _)) = warnings.next_if(|w| w.2 <= stage) {
                        recorded.push((crate::errors::level::DEPRECATED, w, l));
                    }
                    if cc.error_stage <= stage {
                        if let Some((e, file, l)) = error.take() {
                            self.report_fatal(&e, &file, l);
                            return Err(Throw::Fatal);
                        }
                    }
                }
                IfaceStep::Hook(_) if cls.is_interface() => {}
                IfaceStep::Hook(k) => {
                    if let Some(iface) = cls.interfaces.get(k).cloned() {
                        self.interface_gets_implemented(&cls, &iface, &recorded, line)?;
                    }
                }
            }
        }
        // Abstract method check.
        // (`zend_verify_abstract_class`: an explicitly abstract class must
        // still implement its private abstract methods.)
        let explicit_abstract = cls.flags & cflags::EXPLICIT_ABSTRACT != 0;
        if !cls.is_interface() && !cls.is_trait() {
            let mut missing: Vec<String> = Vec::new();
            // Most classes have no abstract method left: found by a walk
            // over the table's values, without the name lookup per method
            // of the ordered walk (which gives the message's order).
            let is_missing = |m: &Rc<Method>| {
                m.is_abstract() && (!explicit_abstract || m.visibility() == flags::PRIVATE)
            };
            let any_missing = cls.methods.values().any(is_missing);
            for lcname in cls.method_order.iter().filter(|_| any_missing) {
                if let Some(m) = cls.methods.get(lcname) {
                    if is_missing(m) {
                        missing.push(format!("{}::{}", m.scope().name.to_string_lossy(), m.name));
                    }
                }
            }
            for pi in &cls.props {
                if explicit_abstract
                    || pi.hooks.is_none()
                    || !cls
                        .prop_map
                        .get(&pi.name)
                        .is_some_and(|x| Rc::ptr_eq(x, pi))
                {
                    continue;
                }
                if let Some(h) = &pi.hooks {
                    let declaring = |hook: &Option<Rc<crate::func::UserFunction>>| {
                        let name = hook
                            .as_ref()
                            .and_then(|g| g.class_name.as_ref())
                            .unwrap_or(&h.class);
                        if self.find_class_named(name).is_some_and(|c| c.is_trait()) {
                            pi.class.to_string_lossy()
                        } else {
                            name.to_string_lossy()
                        }
                    };
                    if h.abstract_get {
                        missing.push(format!("{}::${}::get", declaring(&h.get), pi.name));
                    }
                    if h.abstract_set {
                        missing.push(format!("{}::${}::set", declaring(&h.set), pi.name));
                    }
                }
            }
            if !explicit_abstract {
                for interface in &cls.interfaces {
                    for pi in &interface.props {
                        if let Some(own) = cls.prop_map.get(&pi.name) {
                            // `inherit_property_hook`: a backed readonly
                            // property does not implement an abstract `set`.
                            if pi.hooks.as_ref().is_some_and(|h| h.abstract_set)
                                && own.flags & flags::READONLY != 0
                                && !own.is_virtual()
                                && own.hooks.as_ref().is_none_or(|h| h.set.is_none())
                            {
                                missing.push(format!("{}::${}::set", interface.name, pi.name));
                            }
                            continue;
                        }
                        if let Some(h) = &pi.hooks {
                            if h.abstract_get {
                                missing.push(format!("{}::${}::get", interface.name, pi.name));
                            }
                            if h.abstract_set {
                                missing.push(format!("{}::${}::set", interface.name, pi.name));
                            }
                        }
                    }
                }
            }
            if !missing.is_empty() {
                let n = missing.len();
                let shown: Vec<String> = missing.iter().take(3).cloned().collect();
                let mut list = shown.join(", ");
                if n > 3 {
                    list.push_str(", ...");
                }
                let what = if cls.is_enum() { "Enum" } else { "Class" };
                let s = if n == 1 { "" } else { "s" };
                let msg = if explicit_abstract
                    || cls.is_enum()
                    || cls.flags & crate::class::cflags::ANON != 0
                {
                    format!("{what} {full} must implement {n} abstract method{s} ({list})")
                } else {
                    format!(
                        "{what} {full} contains {n} abstract method{s} and must therefore be declared abstract or implement the remaining method{s} ({list})"
                    )
                };
                return Err(self.fatal_at(&msg, line));
            }
        }
        if cls.is_enum() {
            if let Some(e) = self.verify_enum(&cls) {
                return Err(self.fatal_at(&e, line));
            }
        }
        if let Some((e, l)) = crate::attrs::check_override(&cls) {
            return Err(self.fatal_at(&e, if l == 0 { line } else { l }));
        }
        if !cc.pending.is_empty()
            || !cc.pending_props.is_empty()
            || !cc.pending_consts.is_empty()
            || !deps.is_empty()
        {
            // Nearly linked: declared, so that the classes the pending
            // checks need can be autoloaded and refer back to it. (A link
            // that waits for a nearly linked dependency is not kept, nor
            // one that a nested link completed.)
            if !deps.is_empty() {
                LINK_IMPURE.with(|i| i.set(true));
            }
            guard.declared();
            if !self
                .classes
                .get(&cls.lc_name)
                .is_some_and(|c| Rc::ptr_eq(c, &cls))
            {
                self.register_class(cls.clone());
            }
            LINK_STATE.with(|st| {
                let mut st = st.borrow_mut();
                for n in &cc.unresolved {
                    if !st
                        .delayed
                        .iter()
                        .any(|d| d.eq_ignore_ascii_case(n.as_bytes()))
                    {
                        st.delayed.push(n.clone());
                    }
                }
                st.pending.push(PendingClass {
                    cls: cls.clone(),
                    deps,
                    obligations: cc.pending,
                    properties: cc.pending_props,
                    constants: cc.pending_consts,
                });
            });
            self.load_delayed_classes(&cls.name)?;
            if is_pending(&cls) {
                self.resolve_pending(&cls, Some(&recorded))?;
            } else {
                LINK_IMPURE.with(|i| i.set(true));
            }
        }
        Ok((cls, recorded.finish()))
    }
}

/// Linking state shared by nested class declarations: the classes being
/// linked (in the class table but unlinked in php-src), the classes to
/// autoload for pending variance checks (`CG(delayed_autoloads)`) and the
/// nearly linked classes with pending checks
/// (`CG(delayed_variance_obligations)`). (Thread-local rather than a `Vm`
/// field so that it stays inside this file; it is empty between
/// top-level declarations.)
struct LinkState {
    /// Number of `link_class` calls in progress.
    depth: usize,
    linking: Vec<Rc<ClassDecl>>,
    unlinked_uses: Vec<Rc<ClassDecl>>,
    delayed: Vec<ZStr>,
    pending: Vec<PendingClass>,
}

/// A nearly linked class (`ZEND_ACC_NEARLY_LINKED`).
struct PendingClass {
    cls: Rc<Class>,
    /// Nearly linked parent/interfaces (`OBLIGATION_DEPENDENCY`).
    deps: Vec<Rc<Class>>,
    /// `OBLIGATION_COMPATIBILITY`.
    obligations: Vec<crate::variance::Obligation>,
    properties: Vec<crate::variance::PropertyObligation>,
    constants: Vec<crate::variance::ConstantObligation>,
}

thread_local! {
    static LINK_STATE: RefCell<LinkState> = const {
        RefCell::new(LinkState {
            depth: 0,
            linking: Vec::new(),
            unlinked_uses: Vec::new(),
            delayed: Vec::new(),
            pending: Vec::new(),
        })
    };
    /// `EG(errors)` while `EG(record_errors)`: the warnings recorded by the
    /// classes being linked (outermost first), with their file. Each fiber
    /// has its own: a class loader may suspend it in the middle of a link.
    static RECORDED: FiberLocal<Vec<(ZStr, Recorded)>> = const { FiberLocal::new(Vec::new()) };
}

/// A class whose linking is in progress, by name.
/// Recorded link-time errors: (level, message, line).
type Recorded = Vec<(i64, String, u32)>;

/// The errors one class link records (`zend_begin_record_errors`): they are
/// emitted once the class is declared, or before a fatal error raised in
/// the meantime ([`emit_recorded_before_fatal`]). Dropping it (any exit)
/// discards them (`zend_free_recorded_errors`).
pub(crate) struct RecordedErrors {
    depth: usize,
}

/// `zend_verify_property_hook_variance()` as a class compiles: whether
/// checking the property's type `ty` against its `set` hook's parameter
/// type `value` (`zend_perform_covariant_type_check`) is
/// `INHERITANCE_UNRESOLVED`, which keeps the class from being bound early
/// (`num_hooked_prop_variance_checks`). A class the property's type names
/// that the parameter's type names too needs nothing loaded; any other must
/// be `declared`, even when the parameter takes `object`
/// (`zend_is_class_subtype_of_type` looks it up), and so must the
/// parameter's classes it is compared with. The class itself, `self`,
/// `parent` and `static` count as declared.
pub(crate) fn hook_variance_unresolved(
    ty: &crate::types::TypeDecl,
    value: &crate::types::TypeDecl,
    own: &[u8],
    declared: impl Fn(&ZStr) -> bool,
) -> bool {
    fn names(t: &crate::types::TypeDecl) -> impl Iterator<Item = &ZStr> + Clone {
        t.classes.iter().chain(t.intersections.iter().flatten())
    }
    let declared = |n: &ZStr| {
        matches!(n.as_bytes(), b"self" | b"parent" | b"static")
            || n.as_bytes().eq_ignore_ascii_case(own)
            || declared(n)
    };
    let mut others = names(ty)
        .filter(|n| !names(value).any(|a| a.as_bytes().eq_ignore_ascii_case(n.as_bytes())))
        .peekable();
    if others.peek().is_none() {
        return false;
    }
    !others.all(declared) || !names(value).all(declared)
}

impl RecordedErrors {
    /// (The list is the thread's, and the first use on another fiber's stack
    /// moves lists: [`php_memlimit::lasting`], here and below.)
    fn begin(file: ZStr, initial: Recorded) -> Self {
        RECORDED.with(|r| {
            php_memlimit::lasting(|| {
                let mut r = r.get().borrow_mut();
                r.push((file, initial));
                Self { depth: r.len() }
            })
        })
    }

    fn push(&self, e: (i64, String, u32)) {
        RECORDED.with(|r| {
            let r = php_memlimit::lasting(|| r.get());
            if let Some((_, v)) = r.borrow_mut().get_mut(self.depth - 1) {
                v.push(e);
            }
        });
    }

    /// The errors to emit after the class is declared.
    fn finish(self) -> Recorded {
        RECORDED.with(|r| {
            php_memlimit::lasting(|| r.get())
                .borrow_mut()
                .get_mut(self.depth - 1)
                .map(|(_, v)| std::mem::take(v))
                .unwrap_or_default()
        })
    }
}

impl Drop for RecordedErrors {
    fn drop(&mut self) {
        RECORDED.with(|r| {
            let r = php_memlimit::lasting(|| r.get());
            r.borrow_mut().truncate(self.depth - 1);
        });
    }
}

/// A step of `zend_do_implement_interfaces`, indexing `ce->interfaces`.
#[derive(Clone, Copy)]
enum IfaceStep {
    /// The checks of a stage: 0 for the parent's, `k + 1` for those
    /// against the interface at `k` (`do_interface_implementation`); see
    /// [`crate::variance::ClassCheck`].
    Checks(usize),
    /// `do_implement_interface`: the interface's hook.
    Hook(usize),
}

impl Vm {
    /// `do_implement_interface`: the interface's `interface_gets_implemented`
    /// hook for a class being linked (Serializable's,
    /// `zend_implement_serializable`, is this one's own).
    fn interface_gets_implemented(
        &mut self,
        cls: &Rc<Class>,
        iface: &Rc<Class>,
        recorded: &RecordedErrors,
        line: u32,
    ) -> VmResult<()> {
        if iface.lc_name.as_bytes() == b"serializable" {
            if cls.flags & cflags::EXPLICIT_ABSTRACT == 0
                && (cls.find_method(b"__serialize").is_none()
                    || cls.find_method(b"__unserialize").is_none())
            {
                let msg = format!(
                    "{} implements the Serializable interface, which is deprecated. Implement __serialize() and __unserialize() instead (or in addition, if support for old PHP versions is necessary)",
                    object::display_name(&cls.name)
                );
                recorded.push((crate::errors::level::DEPRECATED, msg, line));
            }
            return Ok(());
        }
        if let Some(f) = iface
            .hooks
            .as_ref()
            .and_then(|h| h.interface_gets_implemented)
        {
            f(self, cls)?;
        }
        Ok(())
    }
}

impl Vm {
    /// `zend_error()` from code a class link runs, an interface's
    /// `interface_gets_implemented` hook: a non-fatal error is recorded with
    /// the class being linked (`EG(record_errors)`) and emitted once the
    /// class is declared, so an exception an error handler throws leaves
    /// the class declared; outside a link, and for a fatal error, it is
    /// raised now.
    ///
    /// # Errors
    /// What raising the error now does (a user error handler's throw, a
    /// fatal error).
    pub fn link_error(&mut self, level: i64, msg: &str, file: &ZStr, line: u32) -> VmResult<()> {
        let fatal = level
            & (crate::errors::level::ERROR
                | crate::errors::level::CORE_ERROR
                | crate::errors::level::COMPILE_ERROR
                | crate::errors::level::USER_ERROR
                | crate::errors::level::RECOVERABLE_ERROR)
            != 0;
        let recorded = !fatal
            && RECORDED.with(|r| match r.get().borrow_mut().last_mut() {
                Some((_, v)) => {
                    v.push((level, msg.to_owned(), line));
                    true
                }
                None => false,
            });
        if recorded {
            Ok(())
        } else {
            self.error_at(level, msg, file, line)
        }
    }
}

/// `zend_error_impl` before a fatal error: the errors recorded by the
/// classes being linked are emitted first, with the user error handler
/// disabled (Zend/zend.c, "Emit any delayed error before handling fatal
/// error").
#[cold]
#[inline(never)]
pub(crate) fn emit_recorded_before_fatal(vm: &mut Vm) {
    let pending: Vec<(ZStr, Recorded)> = RECORDED.with(|r| {
        r.get()
            .borrow_mut()
            .iter_mut()
            .filter(|(_, v)| !v.is_empty())
            .map(|(f, v)| (f.clone(), std::mem::take(v)))
            .collect()
    });
    if pending.is_empty() {
        return;
    }
    let handlers = std::mem::take(&mut vm.error_handlers);
    // The warnings below must not clear the backtrace the pending fatal
    // error already recorded (`note_error_backtrace`).
    let fatal_trace = vm.last_fatal_error_backtrace.take();
    for (file, errors) in pending {
        for (level, msg, line) in errors {
            let _ = vm.error_at(level, &msg, &file, line);
        }
    }
    vm.last_fatal_error_backtrace = fatal_trace;
    vm.error_handlers = handlers;
}

pub(crate) fn unlinked_decl(name: &[u8]) -> Option<Rc<ClassDecl>> {
    LINK_STATE.with(|st| {
        st.borrow()
            .linking
            .iter()
            .rev()
            .find(|d| d.name.eq_ignore_ascii_case(name))
            .cloned()
    })
}

/// Looks up an unlinked class for variance and records the hierarchy dependency.
pub(crate) fn variance_decl(name: &[u8]) -> Option<Rc<ClassDecl>> {
    let decl = unlinked_decl(name)?;
    LINK_STATE.with(|st| {
        let mut st = st.borrow_mut();
        if !st.unlinked_uses.iter().any(|d| Rc::ptr_eq(d, &decl)) {
            st.unlinked_uses.push(decl.clone());
        }
    });
    Some(decl)
}

/// The `%s %pS cannot implement previously implemented interface %pS`
/// compile error of `zend_do_implement_interfaces` (`Zend/zend_inheritance.c`).
#[cold]
fn dup_interface_error(vm: &mut Vm, kind: ClassKind, name: &str, iface: &ZStr, line: u32) -> Throw {
    // `zend_get_object_type_uc`.
    let kind = match kind {
        ClassKind::Trait => "Trait",
        ClassKind::Interface => "Interface",
        ClassKind::Enum => "Enum",
        ClassKind::Class => "Class",
    };
    vm.fatal_at(
        &format!("{kind} {name} cannot implement previously implemented interface {iface}"),
        line,
    )
}

/// `zend_class_redeclaration_error_ex` (`Zend/zend_API.c)`: the message for
/// declaring `new_name` (a class declaration or a `class_alias()` alias)
/// while `old` already holds that name.
#[cold]
pub(crate) fn class_redeclaration_message(new_name: &ZStr, old: &Class) -> String {
    // `zend_get_object_type`.
    let kind = if old.is_trait() {
        "trait"
    } else if old.is_interface() {
        "interface"
    } else if old.is_enum() {
        "enum"
    } else {
        "class"
    };
    match &old.filename {
        Some(file) if old.flags & cflags::INTERNAL == 0 => format!(
            "Cannot redeclare {kind} {new_name} (previously declared in {file}:{})",
            old.line_start
        ),
        _ => format!("Cannot redeclare {kind} {new_name}"),
    }
}

/// Whether a declared class still waits for variance checks.
fn is_pending(cls: &Rc<Class>) -> bool {
    LINK_STATE.with(|st| st.borrow().pending.iter().any(|p| Rc::ptr_eq(&p.cls, cls)))
}

/// Keeps a declaration on the [`LinkState::linking`] stack while it is
/// linked.
struct LinkingGuard(Rc<ClassDecl>);

impl LinkingGuard {
    fn enter(decl: &Rc<ClassDecl>) -> Self {
        LINK_STATE.with(|st| {
            let mut st = st.borrow_mut();
            if st.depth == 0 {
                // A previous top-level declaration ended in a fatal error.
                st.linking.clear();
                st.unlinked_uses.clear();
                st.delayed.clear();
                st.pending.clear();
            }
            st.depth += 1;
            php_memlimit::lasting(|| st.linking.push(decl.clone()));
        });
        LinkingGuard(decl.clone())
    }

    /// The class is declared (nearly linked): no longer unlinked.
    fn declared(&self) {
        LINK_STATE.with(|st| {
            let mut st = st.borrow_mut();
            if let Some(i) = st.linking.iter().rposition(|d| Rc::ptr_eq(d, &self.0)) {
                st.linking.remove(i);
            }
        });
    }
}

impl Drop for LinkingGuard {
    fn drop(&mut self) {
        self.declared();
        LINK_STATE.with(|st| {
            let mut st = st.borrow_mut();
            st.unlinked_uses.retain(|d| !Rc::ptr_eq(d, &self.0));
            st.depth = st.depth.saturating_sub(1);
        });
    }
}

/// What [`build_class`] leaves for [`Vm::link_class`] to do with VM access.
#[derive(Default)]
struct LinkOut {
    /// Abstract trait methods to check against the method that satisfies
    /// them.
    trait_checks: Vec<TraitAbstractCheck>,
    /// `E_COMPILE_WARNING`s raised while binding traits.
    warnings: Vec<String>,
    /// Trait constant values and property defaults that must be identical
    /// once evaluated (`check_trait_property_or_constant_value_compatibility`),
    /// with the error to raise if they are not.
    value_checks: Vec<(ConstExpr, ConstExpr, String)>,
}

/// An abstract trait method (`proto`, still scoped to its trait) that an
/// existing method (`child`) of the class must be compatible with
/// (`zend_add_trait_method` -> `do_inheritance_check_on_method`).
struct TraitAbstractCheck {
    child: Rc<Method>,
    /// For a child that is itself a not yet fixed up trait method: the
    /// trait it comes from (its scope in messages).
    child_trait: Option<ZStr>,
    proto: Rc<Method>,
}

/// A copy of a trait method for the using class, under the name it is
/// added with: it gets its own static variables (`zend_add_trait_method`
/// copies the op array).
fn trait_method_copy(f: &Func, name: &ZStr, scope_lc: &ZStr) -> Func {
    match f {
        Func::User(u) => Func::User(trait_function_copy(u, name, scope_lc, u.class_name.clone())),
        Func::Builtin(_) => f.clone(),
    }
}

/// The hooks of a property that the class `class` gets from a trait: copies
/// whose scope is the class (`zend_do_traits_property_binding`).
fn trait_hooks_copy(
    h: &crate::class::PropHooks,
    class: &ZStr,
    scope_lc: &ZStr,
) -> Rc<crate::class::PropHooks> {
    let copy =
        |u: &Rc<UserFunction>| trait_function_copy(u, &u.name, scope_lc, Some(class.clone()));
    Rc::new(crate::class::PropHooks {
        get: h.get.as_ref().map(copy),
        set: h.set.as_ref().map(copy),
        class: class.clone(),
        ..h.clone()
    })
}

/// The function `u` of a trait copied into the class `scope_lc` names.
fn trait_function_copy(
    u: &Rc<UserFunction>,
    name: &ZStr,
    scope_lc: &ZStr,
    class_name: Option<ZStr>,
) -> Rc<UserFunction> {
    Rc::new(UserFunction {
        // `new_fn->common.function_name = name` (an alias).
        name: name.clone(),
        params: u.params.clone(),
        required: u.required,
        return_type: u.return_type.clone(),
        flags: u.flags,
        // The same ops, the class's scope (`zend_fixup_trait_method`),
        // a run-time cache of its own (`function_add_ref`).
        code: crate::opcode::Code::trait_copy(&u.code, scope_lc),
        line_start: u.line_start,
        line_end: u.line_end,
        held_by: std::cell::Cell::default(),
        doc_comment: u.doc_comment.clone(),
        statics: crate::func::Statics::default(),
        uses: u.uses.clone(),
        class_name,
        attributes: u.attributes.clone(),
        hook_prop: u.hook_prop.clone(),
        call_shape: crate::func::CallShape::default(),
    })
}

/// Whether two functions share their code (`existing_fn->op_array.opcodes
/// == fn->op_array.opcodes`).
fn same_code(a: &Func, b: &Func) -> bool {
    match (a, b) {
        (Func::User(x), Func::User(y)) => x.code.same_ops(&y.code),
        _ => Func::ptr_eq(a, b),
    }
}

/// Applies the modifiers of an `as` rule to a trait method's flags.
fn alias_flags(modifiers: u32, fn_flags: u32) -> u32 {
    if modifiers & flags::VISIBILITY != 0 {
        modifiers | (fn_flags & !flags::VISIBILITY)
    } else {
        modifiers | fn_flags
    }
}

/// `zend_do_traits_method_binding` / `zend_traits_copy_functions` /
/// `zend_add_trait_method` over the method table being built.
struct TraitMethodBinder<'a> {
    class: &'a ZStr,
    lc_class: &'a ZStr,
    weak: &'a Weak<Class>,
    parent: Option<&'a Rc<Class>>,
    traits: &'a [Rc<Class>],
    rules: &'a TraitRules,
    methods: &'a mut NameMap<Rc<Method>>,
    order: &'a mut Vec<ZStr>,
    /// Methods copied from a trait whose scope has not been fixed up to
    /// the class yet: lowercase name -> trait index.
    unfixed: NameMap<usize>,
    checks: &'a mut Vec<TraitAbstractCheck>,
    warnings: &'a mut Vec<String>,
    err: &'a mut Option<String>,
}

impl TraitMethodBinder<'_> {
    /// Binds the non-abstract (`abstract_pass == false`) or the abstract
    /// methods of all used traits.
    fn bind(&mut self, decl: &ClassDecl, abstract_pass: bool) {
        for ti in 0..self.traits.len() {
            let t = self.traits[ti].clone();
            for lcm in &t.method_order {
                let Some(tm) = t.methods.get(lcm) else {
                    continue;
                };
                if tm.is_abstract() != abstract_pass {
                    continue;
                }
                // Aliases with a new name.
                for (ri, r) in decl.trait_rules.iter().enumerate() {
                    let TraitRule::Alias {
                        method,
                        flags: f,
                        alias: Some(a),
                        ..
                    } = r
                    else {
                        continue;
                    };
                    if self.rules.alias_trait.get(ri).copied().flatten() != Some(ti)
                        || !method.eq_ignore_ascii_case(lcm.as_bytes())
                    {
                        continue;
                    }
                    let fl = alias_flags(*f, tm.flags);
                    self.check_private_final(tm.flags, fl, a);
                    self.add(a, a.to_ascii_lowercase(), tm, fl, ti);
                }
                if self
                    .rules
                    .excluded
                    .iter()
                    .any(|(i, ml)| *i == ti && ml == lcm)
                {
                    continue;
                }
                // Aliases that only change the modifiers.
                let mut fl = tm.flags;
                for (ri, r) in decl.trait_rules.iter().enumerate() {
                    if let TraitRule::Alias {
                        method,
                        flags: f,
                        alias: None,
                        ..
                    } = r
                    {
                        if *f != 0
                            && self.rules.alias_trait.get(ri).copied().flatten() == Some(ti)
                            && method.eq_ignore_ascii_case(lcm.as_bytes())
                        {
                            fl = alias_flags(*f, tm.flags);
                        }
                    }
                }
                self.check_private_final(tm.flags, fl, lcm);
                self.add(&tm.name, lcm.clone(), tm, fl, ti);
            }
        }
    }

    /// `zend_traits_check_private_final_inheritance`.
    fn check_private_final(&mut self, orig: u32, fl: u32, name: &ZStr) {
        if orig & flags::FINAL == 0
            && fl & (flags::PRIVATE | flags::FINAL) == flags::PRIVATE | flags::FINAL
            && !name.eq_ignore_ascii_case(b"__construct")
        {
            self.warnings.push(
                "Private methods cannot be final as they are never overridden by other classes"
                    .to_string(),
            );
        }
    }

    /// `zend_add_trait_method`.
    fn add(&mut self, name: &ZStr, key: ZStr, tm: &Rc<Method>, fl: u32, ti: usize) {
        if let Some(existing) = self.methods.get(&key) {
            let ex_trait = self.unfixed.get(&key).copied();
            if ex_trait.is_some()
                && same_code(&existing.func, &tm.func)
                && existing.visibility() == fl & flags::VISIBILITY
            {
                return;
            }
            if fl & flags::ABSTRACT != 0 {
                // The requirement must be satisfied by the existing method.
                self.checks.push(TraitAbstractCheck {
                    child: existing.clone(),
                    child_trait: ex_trait.map(|i| self.traits[i].name.clone()),
                    proto: tm.clone(),
                });
                return;
            }
            match ex_trait {
                // Members of the class itself override trait methods.
                None if Weak::ptr_eq(&existing.scope, self.weak) => return,
                Some(ei) if !existing.is_abstract() => {
                    if self.err.is_none() {
                        *self.err = Some(format!(
                            "Trait method {}::{} has not been applied as {}::{name}, because of collision with {}::{}",
                            self.traits[ti].name,
                            tm.name,
                            self.class,
                            self.traits[ei].name,
                            existing.name
                        ));
                    }
                    return;
                }
                _ => {}
            }
        }
        let proto = inherited_proto_scope(self.parent, &key, self.weak);
        let m = Rc::new(Method {
            name: name.clone(),
            func: trait_method_copy(&tm.func, name, self.lc_class),
            flags: fl | flags::FROM_TRAIT,
            scope: self.weak.clone(),
            proto_scope: proto,
        });
        if self.methods.insert(key.clone(), m).is_none() {
            self.order.push(key.clone());
        }
        self.unfixed.insert(key, ti);
    }
}

/// The resolved trait adaptation rules of a class
/// (`zend_traits_init_trait_structures`).
#[derive(Default)]
struct TraitRules {
    /// (index into the used traits, lowercase method) excluded by
    /// `insteadof`.
    excluded: Vec<(usize, ZStr)>,
    /// For each rule of the declaration: the index of the trait an `as`
    /// rule applies to (`None` for precedence rules).
    alias_trait: Vec<Option<usize>>,
}

/// The nearest ancestor's private static `$name` that `cls` does not
/// inherit into its own static table.
fn inherited_private_static(cls: &Class, name: &[u8]) -> Option<StaticProp> {
    let mut cur = cls.parent.as_ref();
    while let Some(c) = cur {
        if let Some(sp) = c.find_static(name) {
            return (sp.flags & flags::PRIVATE != 0).then(|| sp.clone());
        }
        cur = c.parent.as_ref();
    }
    None
}

/// The prototype root (`zend_get_function_root_class()`) of a method that
/// overrides the parent's same-named one (`do_inheritance_check_on_method()`):
/// a private parent method gives none, and a constructor only keeps an
/// abstract prototype (declared abstract or by an interface).
fn inherited_proto_scope(parent: Option<&Rc<Class>>, lc: &ZStr, own: &Weak<Class>) -> Weak<Class> {
    let Some(pm) = parent.and_then(|p| p.methods.get(lc)) else {
        return own.clone();
    };
    if pm.visibility() == flags::PRIVATE {
        return own.clone();
    }
    if lc.as_bytes() == b"__construct"
        && !pm.is_abstract()
        && !pm
            .proto_scope
            .upgrade()
            .and_then(|p| p.methods.get(lc).cloned())
            .is_some_and(|m| m.is_abstract())
    {
        return own.clone();
    }
    pm.proto_scope.clone()
}

fn is_valid_class_name(n: &[u8]) -> bool {
    /// The bytes a class name may hold: ASCII letters and digits, `_`,
    /// `\\` and every byte from 0x80.
    #[inline(always)]
    #[allow(clippy::inline_always)] // the loop's body
    fn valid(c: u8) -> bool {
        ((c | 0x20).wrapping_sub(b'a') < 26)
            | (c.wrapping_sub(b'0') < 10)
            | (c == b'_')
            | (c == b'\\')
            | (c >= 0x80)
    }
    /// Without a branch inside, so that it is done in one step.
    #[inline(always)]
    #[allow(clippy::inline_always)] // the loop's body
    fn all_valid(w: &[u8; 16]) -> bool {
        w.iter().fold(true, |ok, &c| ok & valid(c))
    }
    // Sixteen bytes at a time, the last sixteen over again.
    if let Some(last) = n.last_chunk::<16>() {
        let (words, _) = n.as_chunks::<16>();
        return words.iter().all(all_valid) && all_valid(last);
    }
    !n.is_empty() && n.iter().all(|&c| valid(c))
}

/// `inherit_property_hook`: a redeclared property keeps the parent's hooks
/// it does not declare itself. An abstract parent hook is satisfied by a
/// backed property (`get` always, `set` unless readonly) and otherwise
/// stays abstract.
fn inherit_prop_hooks(
    parent: Option<&Rc<PropInfo>>,
    child: Option<&Rc<crate::class::PropHooks>>,
    child_flags: u32,
) -> Option<Rc<crate::class::PropHooks>> {
    let Some(ph) = parent.and_then(|p| p.hooks.as_ref()) else {
        return child.cloned();
    };
    let backed = child_flags & flags::VIRTUAL == 0;
    let readonly = child_flags & flags::READONLY != 0;
    let mut h = match child {
        Some(c) => (**c).clone(),
        None => crate::class::PropHooks {
            class: ph.class.clone(),
            ..Default::default()
        },
    };
    let mut changed = false;
    if h.get.is_none() && ph.get.is_some() && !(ph.abstract_get && backed) {
        h.get.clone_from(&ph.get);
        h.final_get = ph.final_get;
        h.abstract_get = ph.abstract_get;
        changed = true;
    }
    if h.set.is_none() && ph.set.is_some() && !(ph.abstract_set && backed && !readonly) {
        h.set.clone_from(&ph.set);
        h.final_set = ph.final_set;
        h.abstract_set = ph.abstract_set;
        changed = true;
    }
    if !changed {
        return child.cloned();
    }
    Some(Rc::new(h))
}

/// The `inherits both ... which is ambiguous` (or final override) error
/// of `do_inherit_constant_check` for an interface constant `c` whose name
/// is already inherited (`existing`) from the parent or another interface.
#[cold]
fn inherited_constant_conflict(
    decl: &ClassDecl,
    display: &ZStr,
    existing: &ClassConst,
    c: &ClassConst,
) -> Option<String> {
    if existing.class == c.class {
        return None;
    }
    if c.flags & flags::FINAL != 0 {
        return Some(format!(
            "{}::{} cannot override final constant {}::{}",
            object::display_name(&existing.class),
            c.name,
            object::display_name(&c.class),
            c.name
        ));
    }
    // `zend_get_object_type_uc(ce)`.
    let kind = match decl.kind {
        ClassKind::Interface => "Interface",
        ClassKind::Trait => "Trait",
        ClassKind::Enum => "Enum",
        ClassKind::Class => "Class",
    };
    Some(format!(
        "{kind} {display} inherits both {}::{} and {}::{}, which is ambiguous",
        object::display_name(&existing.class),
        c.name,
        object::display_name(&c.class),
        c.name
    ))
}

/// The `Access level to C::X must be ... (as in class P)` check of
/// `do_inherit_constant_check` for an own constant (`name`, `fl`) overriding the
/// inherited `parent`.
#[cold]
fn constant_access_level_error(
    display: &ZStr,
    (name, fl): (&ZStr, u32),
    parent: &ClassConst,
    interfaces: &[Rc<Class>],
) -> Option<String> {
    let pv = parent.flags & flags::VISIBILITY;
    if fl & flags::VISIBILITY <= pv {
        return None;
    }
    // `zend_get_object_type(parent_constant->ce)`.
    let kind = if interfaces.iter().any(|i| i.name == parent.class) {
        "interface"
    } else {
        "class"
    };
    Some(format!(
        "Access level to {display}::{name} must be {} (as in {kind} {}){}",
        visibility_name(pv),
        object::display_name(&parent.class),
        if pv == flags::PUBLIC {
            ""
        } else {
            " or weaker"
        }
    ))
}

/// `do_trait_constant_check` for trait constant `tc` of `traits[ti]` that
/// meets `existing`, a constant the class already has (its own, an enum
/// case or one of an earlier trait). Values that need evaluating are
/// compared later by [`Vm::link_class`].
fn trait_constant_conflict(
    class: &ZStr,
    traits: &[Rc<Class>],
    ti: usize,
    existing: &Rc<ClassConst>,
    tc: &Rc<ClassConst>,
    link_out: &mut LinkOut,
) -> Option<String> {
    if existing.is_case {
        return Some(format!(
            "Cannot use trait {t}, because {t}::{n} conflicts with enum case {class}::{n}",
            t = tc.class,
            n = tc.name
        ));
    }
    // `find_first_constant_definition`.
    let first = traits[..ti]
        .iter()
        .find(|t| t.consts.iter().any(|c| c.name == tc.name))
        .map_or_else(|| class.clone(), |t| t.name.clone());
    let msg = format!(
        "{first} and {} define the same constant ({}) in the composition of {class}. However, the definition differs and is considered incompatible. Class was composed",
        tc.class, tc.name
    );
    let mask = flags::VISIBILITY | flags::FINAL;
    if existing.flags & mask != tc.flags & mask || existing.ty != tc.ty {
        return Some(msg);
    }
    match (&existing.expr, &tc.expr) {
        (ConstExpr::Value(a), ConstExpr::Value(b)) => {
            (!php_runtime::ops::is_identical(a, b).unwrap_or(false)).then_some(msg)
        }
        (a, b) => {
            link_out.value_checks.push((a.clone(), b.clone(), msg));
            None
        }
    }
}

/// The property declarations of a trait, including those it got from the
/// traits it uses (its `properties_info` after its own composition).
fn trait_prop_decls(t: &Rc<Class>) -> Vec<crate::class::PropDecl> {
    let mut out: Vec<crate::class::PropDecl> =
        t.decl.as_ref().map(|d| d.props.clone()).unwrap_or_default();
    for inner in &t.traits {
        for p in trait_prop_decls(inner) {
            if !out.iter().any(|q| q.name == p.name) {
                out.push(p);
            }
        }
    }
    out
}

/// `zend_do_traits_property_binding`: the error for a property of trait
/// `traits[ti]` that collides with an own (or earlier trait's) property of
/// `class` in an incompatible way. Traits are bound before inheritance, so
/// inherited properties are not considered here.
#[allow(clippy::mutable_key_type, clippy::too_many_arguments)] // `ZStr` keys hash by content only.
fn trait_property_conflict(
    class: &ZStr,
    traits: &[Rc<Class>],
    ti: usize,
    pd: &crate::class::PropDecl,
    prop_map: &NameMap<Rc<PropInfo>>,
    static_map: &NameMap<usize>,
    static_props: &[StaticProp],
    link_out: &mut LinkOut,
) -> Option<String> {
    let (cflags_, cty, cdefault, chooked) =
        if let Some(e) = prop_map.get(&pd.name).filter(|e| e.class == *class) {
            (
                e.flags,
                e.ty.as_ref(),
                e.default.as_ref(),
                e.hooks.is_some(),
            )
        } else {
            let sp = static_map
                .get(&pd.name)
                .map(|&i| &static_props[i])
                .filter(|sp| sp.class == *class)?;
            (sp.flags, sp.ty.as_ref(), sp.default.as_ref(), false)
        };
    // `find_first_property_definition`.
    let first = traits[..ti]
        .iter()
        .find(|t| trait_prop_decls(t).iter().any(|p| p.name == pd.name))
        .map_or_else(|| class.clone(), |t| t.name.clone());
    let tname = &traits[ti].name;
    if chooked || pd.hooks.is_some() {
        return Some(format!(
            "{first} and {tname} define the same hooked property (${}) in the composition of {class}. Conflict resolution between hooked properties is currently not supported. Class was composed",
            pd.name
        ));
    }
    let msg = format!(
        "{first} and {tname} define the same property (${}) in the composition of {class}. However, the definition differs and is considered incompatible. Class was composed",
        pd.name
    );
    let mask = flags::VISIBILITY | flags::STATIC | flags::READONLY;
    if cflags_ & mask != pd.flags & mask || cty != pd.ty.as_ref() {
        return Some(msg);
    }
    // `check_trait_property_or_constant_value_compatibility`; defaults that
    // need evaluating are compared by `Vm::link_class`.
    match (cdefault, pd.default.as_ref()) {
        (None, None) => None,
        (Some(ConstExpr::Value(x)), Some(ConstExpr::Value(y))) => {
            (!php_runtime::ops::is_identical(x, y).unwrap_or(false)).then_some(msg)
        }
        (Some(a @ ConstExpr::Code(_)), Some(b)) | (Some(a), Some(b @ ConstExpr::Code(_))) => {
            link_out.value_checks.push((a.clone(), b.clone(), msg));
            None
        }
        _ => Some(msg),
    }
}

fn visibility_name(f: u32) -> &'static str {
    match f & flags::VISIBILITY {
        flags::PRIVATE => "private",
        flags::PROTECTED => "protected",
        _ => "public",
    }
}

/// `do_inherit_property` for a static property `pd` declared in class
/// `name`: an inherited non-static property cannot become static, and an
/// inherited static one may only widen its visibility.
#[cold]
#[allow(clippy::mutable_key_type)] // ZStr's cached-hash cell never changes Hash/Eq
fn static_prop_override_error(
    pd: &crate::class::PropDecl,
    name: &ZStr,
    prop_map: &NameMap<Rc<PropInfo>>,
    static_map: &NameMap<usize>,
    static_props: &[StaticProp],
) -> Option<String> {
    if let Some(e) = prop_map
        .get(&pd.name)
        .filter(|e| e.class != *name && e.visibility() != flags::PRIVATE)
    {
        return Some(format!(
            "Cannot redeclare non static {}::${} as static {}::${}",
            object::display_name(&e.class),
            pd.name,
            object::display_name(name),
            pd.name
        ));
    }
    let sp = &static_props[*static_map.get(&pd.name)?];
    let parent_vis = sp.flags & flags::VISIBILITY;
    if sp.class == *name
        || parent_vis == flags::PRIVATE
        || pd.flags & flags::VISIBILITY <= parent_vis
    {
        return None;
    }
    Some(format!(
        "Access level to {}::${} must be {} (as in class {}){}",
        name.to_string_lossy(),
        pd.name,
        visibility_name(sp.flags),
        sp.class.to_string_lossy(),
        if parent_vis == flags::PUBLIC {
            ""
        } else {
            " or weaker"
        }
    ))
}

/// Checks overriding rules; returns (message, line).
fn check_method_inheritance(cls: &Rc<Class>) -> Option<(String, u32)> {
    if let Some(parent) = &cls.parent {
        if let Some(e) = check_parent_methods(cls, parent) {
            return Some(e);
        }
    }
    check_interface_methods(cls)
}

/// `do_inherit_method` for the methods of interfaces the parent does not
/// already implement: an implementing method (own, from a trait or
/// inherited) must be public and keep the staticness. Interfaces are
/// checked too: an own method, or one taken from an earlier parent
/// interface, against each parent interface's method
/// (`do_interface_implementation`).
fn check_interface_methods(cls: &Rc<Class>) -> Option<(String, u32)> {
    for iface in &cls.interfaces {
        if cls
            .parent
            .as_ref()
            .is_some_and(|p| p.interfaces.iter().any(|i| Rc::ptr_eq(i, iface)))
        {
            continue;
        }
        for lc in &iface.method_order {
            let (Some(im), Some(m)) = (iface.methods.get(lc), cls.methods.get(lc)) else {
                continue;
            };
            if Rc::ptr_eq(im, m) {
                continue;
            }
            if im.is_static() == m.is_static() && m.visibility() == flags::PUBLIC {
                continue;
            }
            let line = crate::variance::func_location(&m.func).1;
            let iname = object::display_name(&iface.name);
            let cname = object::display_name(&m.scope().name);
            if im.is_static() != m.is_static() {
                let msg = if m.is_static() {
                    format!(
                        "Cannot make non static method {iname}::{}() static in class {cname}",
                        m.name
                    )
                } else {
                    format!(
                        "Cannot make static method {iname}::{}() non static in class {cname}",
                        m.name
                    )
                };
                return Some((msg, line));
            }
            if m.visibility() != flags::PUBLIC {
                return Some((
                    format!(
                        "Access level to {cname}::{}() must be public (as in class {iname})",
                        m.name
                    ),
                    line,
                ));
            }
        }
    }
    None
}

/// `do_inheritance_check_on_method` (all but the signature) for the
/// methods overriding a parent method.
fn check_parent_methods(cls: &Rc<Class>, parent: &Rc<Class>) -> Option<(String, u32)> {
    for (lc, m) in &cls.methods {
        // (The class's own methods only, tested before the parent's table
        // is probed: an inherited method costs no hash.)
        if !m.is_scope(cls) {
            continue;
        }
        let Some(pm) = parent.methods.get(lc) else {
            continue;
        };
        if Rc::ptr_eq(m, pm) {
            continue;
        }
        let line = match &m.func {
            Func::User(u) => u.line_start,
            Func::Builtin(_) => 0,
        };
        // A private parent method imposes nothing unless it is abstract or
        // the constructor (`do_inheritance_check_on_method`).
        if pm.visibility() == flags::PRIVATE && !pm.is_abstract() && lc.as_bytes() != b"__construct"
        {
            continue;
        }
        if pm.flags & flags::FINAL != 0 {
            return Some((
                format!(
                    "Cannot override final method {}::{}()",
                    object::display_name(&pm.scope().name),
                    pm.name
                ),
                line,
            ));
        }
        if pm.is_static() && !m.is_static() {
            return Some((
                format!(
                    "Cannot make static method {}::{}() non static in class {}",
                    object::display_name(&pm.scope().name),
                    pm.name,
                    object::display_name(&cls.name)
                ),
                line,
            ));
        }
        if !pm.is_static() && m.is_static() {
            return Some((
                format!(
                    "Cannot make non static method {}::{}() static in class {}",
                    object::display_name(&pm.scope().name),
                    pm.name,
                    object::display_name(&cls.name)
                ),
                line,
            ));
        }
        if !pm.is_abstract() && m.is_abstract() {
            return Some((
                format!(
                    "Cannot make non abstract method {}::{}() abstract in class {}",
                    object::display_name(&pm.scope().name),
                    pm.name,
                    object::display_name(&cls.name)
                ),
                line,
            ));
        }
        // Constructors only inherit a prototype (and its visibility) from
        // an abstract or interface declaration, which may sit further up
        // than the parent (`parent = proto` in
        // `do_inheritance_check_on_method`).
        let mut as_in = pm.scope();
        if lc.as_bytes() == b"__construct" {
            let proto = pm.proto_scope.upgrade();
            let proto_abstract = proto.as_ref().is_some_and(|p| {
                p.is_interface() || p.methods.get(lc).is_some_and(|pr| pr.is_abstract())
            });
            if !pm.is_abstract() && !proto_abstract {
                continue;
            }
            if let Some(p) = proto {
                as_in = p;
            }
        }
        let pv = pm.visibility();
        let v = m.visibility();
        let weaker = match pv {
            flags::PUBLIC => v != flags::PUBLIC,
            flags::PROTECTED => v == flags::PRIVATE,
            _ => false,
        };
        if weaker {
            return Some((
                format!(
                    "Access level to {}::{}() must be {} (as in class {}){}",
                    cls.name.to_string_lossy(),
                    m.name,
                    visibility_name(pv),
                    as_in.name.to_string_lossy(),
                    if pv == flags::PROTECTED {
                        " or weaker"
                    } else {
                        ""
                    }
                ),
                line,
            ));
        }
    }
    None
}

/// Builds the class entry (inside `Rc::new_cyclic`).
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn build_class(
    decl: &Rc<ClassDecl>,
    weak: &Weak<Class>,
    parent: Option<Rc<Class>>,
    interfaces: Vec<Rc<Class>>,
    direct_ifaces: &[Rc<Class>],
    traits: Vec<Rc<Class>>,
    rules: &TraitRules,
    cflag: u32,
    is_anon: bool,
    err: &mut Option<String>,
    link_out: &mut LinkOut,
) -> Class {
    let name = decl.name.clone();
    let display = object::display_name(&name);
    // Upper bounds of the table sizes (inherited members may be overridden
    // in place), so the tables are built without regrowing, as
    // `zend_hash_extend` sizes them in `zend_do_inheritance`.
    let nconsts = parent.as_ref().map_or(0, |p| p.consts.len())
        + interfaces.iter().map(|i| i.consts.len()).sum::<usize>()
        + traits.iter().map(|t| t.consts.len()).sum::<usize>()
        + decl.consts.len()
        + decl.cases.len();
    let mut consts: Vec<Rc<ClassConst>> = Vec::with_capacity(nconsts);
    let mut const_map: NameMap<usize> = name_map_with_capacity(nconsts);
    let add_const =
        |c: Rc<ClassConst>, consts: &mut Vec<Rc<ClassConst>>, map: &mut NameMap<usize>| {
            if let Some(&i) = map.get(&c.name) {
                consts[i] = c;
            } else {
                map.insert(c.name.clone(), consts.len());
                consts.push(c);
            }
        };
    if let Some(p) = &parent {
        for c in &p.consts {
            if c.flags & flags::PRIVATE == 0 {
                add_const(c.clone(), &mut consts, &mut const_map);
            }
        }
    }
    // `do_inherit_iface_constant` / `do_inherit_constant_check`: own and
    // trait constants (bound first in `zend_do_link_class`) shadow the
    // interface ones, which are only checked against them below.
    let is_own = |n: &ZStr| {
        decl.consts.iter().any(|cd| cd.name == *n)
            || traits
                .iter()
                .any(|t| t.consts.iter().any(|tc| tc.name == *n))
    };
    let mut iface_overridden: Vec<Rc<ClassConst>> = Vec::new();
    for i in &interfaces {
        for c in &i.consts {
            if is_own(&c.name) {
                iface_overridden.push(c.clone());
            } else if let Some(&idx) = const_map.get(&c.name) {
                if err.is_none() {
                    *err = inherited_constant_conflict(decl, &display, &consts[idx], c);
                }
            } else {
                add_const(c.clone(), &mut consts, &mut const_map);
            }
        }
    }
    // Own constants and enum cases in declaration order (`zend_compile_
    // class_decl` adds both to `constants_table` as they appear, the order
    // `ReflectionClass::getConstants()` shows).
    for member in decl.own_constants() {
        let (is_case, idx) = match member {
            crate::class::OwnConstant::Case(idx) => (true, idx),
            crate::class::OwnConstant::Const(idx) => (false, idx),
        };
        if is_case {
            let (cname, value, _line) = &decl.cases[idx];
            add_const(
                Rc::new(ClassConst {
                    name: cname.clone(),
                    value: crate::class::ResetCell::new(None),
                    expr: value.clone().unwrap_or(ConstExpr::Value(Value::Null)),
                    flags: flags::PUBLIC,
                    class: name.clone(),
                    ty: None,
                    is_case: true,
                    evaluating: Cell::new(false),
                    doc_comment: decl.case_doc_comments.get(idx).cloned().flatten(),
                    attributes: decl.case_attributes.get(idx).cloned().unwrap_or_default(),
                }),
                &mut consts,
                &mut const_map,
            );
            continue;
        }
        let cd = &decl.consts[idx];
        if let Some(&i) = const_map.get(&cd.name) {
            let existing = &consts[i];
            if existing.flags & flags::FINAL != 0 && err.is_none() {
                *err = Some(format!(
                    "{}::{} cannot override final constant {}::{}",
                    display,
                    cd.name,
                    object::display_name(&existing.class),
                    cd.name
                ));
            }
            if err.is_none() {
                *err = constant_access_level_error(
                    &display,
                    (&cd.name, cd.flags),
                    existing,
                    &interfaces,
                );
            }
        }
        for ic in iface_overridden.iter().filter(|c| c.name == cd.name) {
            if ic.flags & flags::FINAL != 0 && err.is_none() {
                *err = Some(format!(
                    "{display}::{} cannot override final constant {}::{}",
                    cd.name,
                    object::display_name(&ic.class),
                    cd.name
                ));
            }
            if err.is_none() {
                *err = constant_access_level_error(&display, (&cd.name, cd.flags), ic, &interfaces);
            }
        }
        let value = match &cd.value {
            ConstExpr::Value(v) if cd.ty.is_none() => Some(v.clone()),
            _ => None,
        };
        add_const(
            Rc::new(ClassConst {
                name: cd.name.clone(),
                value: crate::class::ResetCell::new(value),
                expr: cd.value.clone(),
                flags: cd.flags,
                class: name.clone(),
                ty: cd.ty.clone(),
                is_case: false,
                evaluating: Cell::new(false),
                doc_comment: cd.doc_comment.clone(),
                attributes: cd.attributes.clone(),
            }),
            &mut consts,
            &mut const_map,
        );
    }

    // `zend_do_traits_constant_binding` (traits are bound before
    // inheritance, so a constant inherited from the parent or an interface
    // is overridden, subject to `do_inherit_constant_check`).
    for (ti, t) in traits.iter().enumerate() {
        for c in &t.consts {
            if let Some(&i) = const_map.get(&c.name) {
                let existing = consts[i].clone();
                if existing.class == name {
                    if err.is_none() {
                        *err = trait_constant_conflict(&name, &traits, ti, &existing, c, link_out);
                    }
                    continue;
                }
                if existing.flags & flags::FINAL != 0 && err.is_none() {
                    *err = Some(format!(
                        "{display}::{} cannot override final constant {}::{}",
                        c.name,
                        object::display_name(&existing.class),
                        c.name
                    ));
                }
            }
            for ic in iface_overridden.iter().filter(|ic| ic.name == c.name) {
                if ic.flags & flags::FINAL != 0 && err.is_none() {
                    *err = Some(format!(
                        "{display}::{} cannot override final constant {}::{}",
                        c.name,
                        object::display_name(&ic.class),
                        c.name
                    ));
                }
                if err.is_none() {
                    *err =
                        constant_access_level_error(&display, (&c.name, c.flags), ic, &interfaces);
                }
            }
            let nc = ClassConst {
                class: name.clone(),
                value: crate::class::ResetCell::new(None),
                evaluating: Cell::new(false),
                ..(**c).clone()
            };
            add_const(Rc::new(nc), &mut consts, &mut const_map);
        }
    }

    // Properties: (declaration, owner, index of the trait it comes from).
    // Own declarations are borrowed; enum and trait ones are made here.
    let mut all_props: Vec<(
        std::borrow::Cow<'_, crate::class::PropDecl>,
        ZStr,
        Option<usize>,
    )> = Vec::new();
    if decl.kind == ClassKind::Enum {
        let mk = |n: &str, ty: crate::types::TypeDecl| crate::class::PropDecl {
            name: ZStr::from(n),
            default: None,
            flags: flags::PUBLIC | flags::READONLY,
            ty: Some(ty),
            doc_comment: None,
            attributes: Vec::new(),
            line: decl.line_start,
            hooks: None,
        };
        all_props.push((
            std::borrow::Cow::Owned(mk(
                "name",
                crate::types::TypeDecl::simple(crate::types::mask::STRING),
            )),
            name.clone(),
            None,
        ));
        if let Some(b) = decl.backing {
            all_props.push((
                std::borrow::Cow::Owned(mk("value", crate::types::TypeDecl::simple(b))),
                name.clone(),
                None,
            ));
        }
    }
    // Own properties first; trait properties are bound after them
    // (`zend_do_traits_property_binding`).
    for p in &decl.props {
        all_props.push((std::borrow::Cow::Borrowed(p), name.clone(), None));
    }
    for (ti, t) in traits.iter().enumerate() {
        for mut p in trait_prop_decls(t) {
            p.hooks = p.hooks.map(|h| trait_hooks_copy(&h, &name, &decl.lc_name));
            all_props.push((std::borrow::Cow::Owned(p), name.clone(), Some(ti)));
        }
    }
    let nstatic_decls = all_props
        .iter()
        .filter(|(pd, _, _)| pd.flags & flags::STATIC != 0)
        .count();
    let ninstance_decls = all_props.len() - nstatic_decls;
    let mut props: Vec<Rc<PropInfo>> = parent.as_ref().map(|p| p.props.clone()).unwrap_or_default();
    props.reserve(ninstance_decls);
    let mut prop_map: NameMap<Rc<PropInfo>> =
        name_map_with_capacity(parent.as_ref().map_or(0, |p| p.prop_map.len()) + ninstance_decls);
    let nstatics = parent.as_ref().map_or(0, |p| p.static_props.len()) + nstatic_decls;
    let mut static_props: Vec<StaticProp> = Vec::with_capacity(nstatics);
    let mut static_map: NameMap<usize> = name_map_with_capacity(nstatics);
    if let Some(p) = &parent {
        if p.prop_map
            .values()
            .all(|pi| pi.visibility() != flags::PRIVATE)
        {
            // Every entry is inherited: the map copied whole.
            prop_map.clone_from(&p.prop_map);
            prop_map.reserve(ninstance_decls);
        } else {
            for (k, pi) in &p.prop_map {
                if pi.visibility() != flags::PRIVATE {
                    prop_map.insert(k.clone(), pi.clone());
                }
            }
        }
        for sp in &p.static_props {
            if sp.flags & flags::PRIVATE == 0 {
                static_map.insert(sp.name.clone(), static_props.len());
                static_props.push(sp.clone());
            }
        }
    }
    let mut keeps_props = parent.as_ref().is_none_or(|p| {
        p.hooks.is_none() && p.flags & (cflags::KEEPS_PROPS | cflags::INTERNAL) != 0
    });
    for (pd, owner, from_trait) in all_props {
        if let Some(ti) = from_trait {
            if let Some(e) = trait_property_conflict(
                &name,
                &traits,
                ti,
                &pd,
                &prop_map,
                &static_map,
                &static_props,
                link_out,
            ) {
                if err.is_none() {
                    *err = Some(e);
                }
                continue;
            }
            let own = |c: &ZStr| *c == name;
            if prop_map.get(&pd.name).is_some_and(|e| own(&e.class))
                || static_map
                    .get(&pd.name)
                    .is_some_and(|&i| own(&static_props[i].class))
            {
                // Compatible with the own declaration: nothing to add.
                continue;
            }
            if cflag & cflags::READONLY != 0 && pd.flags & flags::READONLY == 0 && err.is_none() {
                *err = Some(format!(
                    "Readonly class {} cannot use trait with a non-readonly property {}::${}",
                    name, traits[ti].name, pd.name
                ));
            }
        }
        // The maps do not change until this declaration is added: looked
        // up once.
        let existing = prop_map.get(&pd.name).cloned();
        let existing_static = static_map.get(&pd.name).copied();
        // `do_inherit_property`: a final parent property cannot be redeclared.
        let inherited_final = existing
            .as_ref()
            .filter(|e| e.class != name)
            .map(|e| (e.flags, e.class.clone()))
            .or_else(|| {
                existing_static
                    .map(|i| &static_props[i])
                    .filter(|sp| sp.class != name)
                    .map(|sp| (sp.flags, sp.class.clone()))
            });
        if let Some((f, owner_class)) = inherited_final {
            if f & flags::FINAL != 0 && err.is_none() {
                *err = Some(format!(
                    "Cannot override final property {owner_class}::${}",
                    pd.name
                ));
            }
        }
        if let (Some(ph), Some(ch)) = (
            existing
                .as_ref()
                .filter(|e| e.class != name)
                .and_then(|e| e.hooks.as_ref()),
            pd.hooks.as_ref(),
        ) {
            let fin = if ph.final_get && ch.get.is_some() {
                Some("get")
            } else if ph.final_set && ch.set.is_some() {
                Some("set")
            } else {
                None
            };
            if let Some(kind) = fin {
                if err.is_none() {
                    *err = Some(format!(
                        "Cannot override final property hook {}::${}::{kind}()",
                        ph.class, pd.name
                    ));
                }
            }
        }
        if pd.flags & flags::STATIC != 0 {
            if err.is_none() {
                *err =
                    static_prop_override_error(&pd, &name, &prop_map, &static_map, &static_props);
            }
            let sp = StaticProp {
                name: pd.name.clone(),
                flags: pd.flags,
                ty: pd.ty.clone(),
                class: owner.clone(),
                cell: Rc::new(RefCell::new(Value::UNDEF)),
                default: pd.default.clone(),
                initialized: Rc::new(crate::class::StaticState::new(false)),
                doc_comment: pd.doc_comment.clone(),
            };
            if let Some(i) = existing_static {
                static_props[i] = sp;
            } else {
                static_map.insert(pd.name.clone(), static_props.len());
                static_props.push(sp);
            }
            continue;
        }
        let slot = match &existing {
            Some(e) => {
                if e.visibility() == flags::PRIVATE {
                    u32::try_from(props.len()).unwrap_or(0)
                } else {
                    let weaker = match e.visibility() {
                        flags::PUBLIC => pd.flags & flags::VISIBILITY != flags::PUBLIC,
                        flags::PROTECTED => pd.flags & flags::PRIVATE != 0,
                        _ => false,
                    };
                    // `do_inherit_property`: an abstract (hooked) parent
                    // property may be implemented by a readonly one.
                    if e.flags & flags::READONLY != pd.flags & flags::READONLY
                        && e.flags & flags::ABSTRACT == 0
                        && err.is_none()
                    {
                        *err =
                            Some(format!(
                            "Cannot redeclare {}readonly property {}::${} as {}readonly {}::${}",
                            if e.flags & flags::READONLY != 0 { "" } else { "non-" },
                            object::display_name(&e.class),
                            pd.name,
                            if pd.flags & flags::READONLY != 0 { "" } else { "non-" },
                            display,
                            pd.name
                        ));
                    }
                    // Set visibility may only be the parent's (or weaker);
                    // get-only virtual parents have none.
                    let parent_get_only = e.is_virtual()
                        && e.hooks
                            .as_ref()
                            .is_some_and(|h| h.set.is_none() && !h.abstract_set);
                    if pd.flags & flags::SET_MASK != 0 && !parent_get_only && err.is_none() {
                        let parent_set = match e.flags & flags::SET_MASK {
                            0 => match e.visibility() {
                                flags::PRIVATE => flags::SET_PRIVATE,
                                flags::PROTECTED => flags::SET_PROTECTED,
                                _ => flags::SET_PUBLIC,
                            },
                            s => s,
                        };
                        if pd.flags & flags::SET_MASK > parent_set {
                            let shown = if e.flags & flags::SET_PRIVATE != 0 {
                                "private(set)"
                            } else if e.flags & flags::SET_PROTECTED != 0 {
                                "protected(set)"
                            } else {
                                "omitted"
                            };
                            *err = Some(format!(
                                "Set access level of {}::${} must be {shown} (as in class {}){}",
                                name,
                                pd.name,
                                e.class,
                                if e.flags & flags::SET_MASK == 0 {
                                    ""
                                } else {
                                    " or weaker"
                                }
                            ));
                        }
                    }
                    // (After the readonly and set-visibility checks, the
                    // order `do_inherit_property()` reports them in.)
                    if weaker && err.is_none() {
                        *err = Some(format!(
                            "Access level to {}::${} must be {} (as in class {}){}",
                            display,
                            pd.name,
                            visibility_name(e.flags),
                            object::display_name(&e.class),
                            if e.visibility() == flags::PROTECTED {
                                " or weaker"
                            } else {
                                ""
                            }
                        ));
                    }
                    // `do_inherit_property()` gives the child the parent's
                    // offset unless the parent's property is virtual: a
                    // backed property that implements a virtual one (an
                    // abstract hooked property, an interface's) has a slot
                    // of its own, in the child's declaration order.
                    if e.is_virtual() && pd.flags & flags::VIRTUAL == 0 {
                        u32::try_from(props.len()).unwrap_or(0)
                    } else {
                        e.slot
                    }
                }
            }
            None => u32::try_from(props.len()).unwrap_or(0),
        };
        if let Some(sp) = existing_static {
            let sp = &static_props[sp];
            if err.is_none() {
                *err = Some(format!(
                    "Cannot redeclare static {}::${} as non static {}::${}",
                    object::display_name(&sp.class),
                    pd.name,
                    display,
                    pd.name
                ));
            }
        }
        let mut pflags = pd.flags;
        if let Some(e) = existing
            .as_ref()
            .filter(|e| e.visibility() != flags::PRIVATE && !e.is_virtual())
        {
            // The parent's slot keeps its "not uninitialized" flag when a
            // virtual child removes its default; a child that adds the
            // first hooks gets a fresh, uninitialized slot instead.
            if pflags & flags::VIRTUAL != 0
                && pd.default.is_none()
                && pd.ty.is_some()
                && e.hooks.is_some()
                && (e.default.is_some() || e.flags & flags::DEFAULT_UNSET != 0)
            {
                pflags |= flags::DEFAULT_UNSET;
            }
            pflags &= !flags::VIRTUAL;
        }
        let pi = Rc::new(PropInfo {
            name: pd.name.clone(),
            slot,
            flags: pflags,
            ty: pd.ty.clone(),
            class: owner,
            default: pd.default.clone().or_else(|| {
                (pflags & flags::VIRTUAL == 0 && pd.ty.is_none())
                    .then_some(ConstExpr::Value(Value::Null))
            }),
            doc_comment: pd.doc_comment.clone(),
            attributes: pd.attributes.clone().into(),
            hooks: inherit_prop_hooks(
                existing
                    .as_ref()
                    .filter(|e| e.visibility() != flags::PRIVATE),
                pd.hooks.as_ref(),
                pflags,
            ),
        });
        if let Some(e) = existing
            .as_ref()
            .filter(|e| e.visibility() != flags::PRIVATE)
        {
            let special = flags::VIRTUAL | flags::READONLY | flags::SET_MASK;
            let mask = |p: &PropInfo| p.ty.as_ref().map(|t| t.mask);
            keeps_props &= pi.slot == e.slot
                && (pi.flags ^ e.flags) & special == 0
                && pi.hooks.is_none()
                && e.hooks.is_none()
                && mask(&pi) == mask(e);
        }
        if pi.is_virtual() && pi.default.is_some() && err.is_none() {
            *err = Some(format!(
                "Cannot specify default value for virtual hooked property {}::${}",
                display, pd.name
            ));
        }
        if !pi.is_virtual()
            && pi.hooks.as_ref().is_some_and(|h| {
                h.set.is_some()
                    && h.get
                        .as_ref()
                        .is_some_and(|g| g.flags & flags::RETURN_REF != 0)
            })
            && err.is_none()
        {
            *err = Some(format!(
                "Get hook of backed property {}::{} with set hook may not return by reference",
                display, pd.name
            ));
        }
        // `zend_verify_hooked_property`: a virtual property with only one
        // hook cannot have a separate set visibility.
        if pi.is_virtual() && pflags & flags::SET_MASK != 0 && err.is_none() {
            if let Some(h) = pi.hooks.as_ref() {
                if h.get.is_none() || h.set.is_none() {
                    let only = if h.get.is_none() { "set" } else { "get" };
                    *err = Some(format!(
                        "{only}-only virtual property {display}::${} must not specify asymmetric visibility",
                        pd.name
                    ));
                }
            }
        }
        if (slot as usize) < props.len() {
            props[slot as usize] = pi.clone();
        } else {
            props.push(pi.clone());
        }
        prop_map.insert(pd.name.clone(), pi);
    }
    // `do_interface_implementation()`: a property an interface declares
    // (abstract, hooked) that the class does not have is the class's too,
    // as the interface declared it (`do_inherit_property()`):
    // `property_exists()` and reflection find it, after the class's own
    // and its parent's. An interface takes those of the interfaces it
    // extends the same way.
    for interface in &interfaces {
        for inherited in &interface.props {
            if prop_map.contains_key(&inherited.name) {
                continue;
            }
            let pi = Rc::new(PropInfo {
                slot: u32::try_from(props.len()).unwrap_or(0),
                ..(**inherited).clone()
            });
            props.push(pi.clone());
            prop_map.insert(pi.name.clone(), pi);
        }
    }
    // Private props of this class must be accessible by name too.

    // Methods. A concrete class has every interface method among its own,
    // trait or inherited ones; only an interface or an abstract class can
    // take new entries from its interfaces.
    let ntrait_methods = traits.iter().map(|t| t.method_order.len()).sum::<usize>();
    let niface_methods = if decl.kind == ClassKind::Interface || cflag & cflags::ABSTRACT != 0 {
        interfaces
            .iter()
            .map(|i| i.method_order.len())
            .sum::<usize>()
    } else {
        0
    };
    let nmethods = decl.methods.len()
        + if decl.kind == ClassKind::Enum {
            crate::builtins::enum_methods().len()
        } else {
            0
        }
        + ntrait_methods
        + decl.trait_rules.len()
        + parent.as_ref().map_or(0, |p| p.method_order.len())
        + niface_methods;
    let mut methods: NameMap<Rc<Method>> = name_map_with_capacity(nmethods);
    let mut method_order: Vec<ZStr> = Vec::with_capacity(nmethods);
    // Own methods first (for get_class_methods order), then trait methods,
    // then inherited ones.
    for md in &decl.methods {
        let lc = md.lc_name.clone();
        let proto = inherited_proto_scope(parent.as_ref(), &lc, weak);
        let m = Rc::new(Method {
            name: md.name.clone(),
            func: Func::User(md.func.clone()),
            flags: md.flags,
            scope: weak.clone(),
            proto_scope: proto,
        });
        if methods.insert(lc.clone(), m).is_none() {
            method_order.push(lc);
        }
    }
    if decl.kind == ClassKind::Enum {
        for (i, (sig, fl, h)) in crate::builtins::enum_methods().into_iter().enumerate() {
            if i > 0 && decl.backing.is_none() {
                break;
            }
            let s = crate::builtins::sig::parse_sig_borrowed(sig);
            let lc = ZStr::from(s.name.to_ascii_lowercase());
            if methods.contains_key(&lc) {
                // `zend_enum_register_func` (the name is the known string
                // it registers: `cases`, `from`, `tryfrom`).
                if err.is_none() {
                    *err = Some(format!("Cannot redeclare {display}::{lc}()"));
                }
                continue;
            }
            let name = s.name;
            let b = crate::func::Builtin::new(ZStr::from(name), s.into(), fl, h);
            method_order.push(lc.clone());
            methods.insert(
                lc,
                Rc::new(Method {
                    name: ZStr::from(name),
                    func: Func::Builtin(Rc::new(b)),
                    flags: fl,
                    scope: weak.clone(),
                    proto_scope: weak.clone(),
                }),
            );
        }
    }
    // `zend_do_traits_method_binding`: non-abstract trait methods are bound
    // before inheritance, abstract ones (requirements) after it.
    let mut binder = TraitMethodBinder {
        class: &name,
        lc_class: &decl.lc_name,
        weak,
        parent: parent.as_ref(),
        traits: &traits,
        rules,
        methods: &mut methods,
        order: &mut method_order,
        unfixed: name_map_with_capacity(ntrait_methods),
        checks: &mut link_out.trait_checks,
        warnings: &mut link_out.warnings,
        err,
    };
    binder.bind(decl, false);
    // `zend_fixup_trait_method`: the copies now belong to the class.
    binder.unfixed.clear();
    if let Some(p) = &parent {
        // (One probe of the class's table per name: `entry`, where
        // `contains_key` and then `insert` hashed the name twice.)
        for lc in &p.method_order {
            if let crate::name_map::Entry::Vacant(slot) = binder.methods.entry(lc.clone()) {
                if let Some(m) = p.methods.get(lc) {
                    binder.order.push(lc.clone());
                    slot.insert(m.clone());
                }
            }
        }
    }
    binder.bind(decl, true);
    // `zend_do_implement_interfaces`: the interfaces the declaration names
    // come before the ones they extend, so a method an interface overrides
    // is taken from it and not from the interface it extends (each named
    // interface already holds every method it inherits).
    for i in direct_ifaces.iter().chain(&interfaces) {
        for lc in &i.method_order {
            if let crate::name_map::Entry::Vacant(slot) = methods.entry(lc.clone()) {
                if let Some(m) = i.methods.get(lc) {
                    method_order.push(lc.clone());
                    slot.insert(m.clone());
                }
            }
        }
    }
    let mut cflag = cflag;
    if decl.kind == ClassKind::Interface {
        cflag |= cflags::ABSTRACT;
    }
    if let Some(p) = &parent {
        if p.flags & cflags::HAS_ANCESTOR_PRIVATE != 0
            || p.prop_map
                .values()
                .any(|pi| pi.visibility() == flags::PRIVATE)
            || p.static_props
                .iter()
                .any(|sp| sp.flags & flags::PRIVATE != 0)
        {
            cflag |= cflags::HAS_ANCESTOR_PRIVATE;
        }
        // The object handlers are the parent's (`create_object` is
        // inherited): its native state, and no `clone_obj`.
        cflag |= p.flags & (cflags::NATIVE_STATE | cflags::NO_CLONE);
    }
    if keeps_props {
        cflag |= cflags::KEEPS_PROPS;
    }
    let code = |e: &ConstExpr| matches!(e, ConstExpr::Code(_));
    let code_props = |props: &[Rc<PropInfo>], statics: &[StaticProp]| {
        props.iter().any(|p| p.default.as_ref().is_some_and(code))
            || statics.iter().any(|p| p.default.as_ref().is_some_and(code))
    };
    // (The property tables of C's classes begin with their parent's, with
    // what is private there or declared again here; a constant declared
    // again is not looked at.)
    if consts.iter().any(|k| k.is_case || code(&k.expr))
        || code_props(&props, &static_props)
        || std::iter::successors(parent.as_ref(), |p| p.parent.as_ref())
            .take_while(|p| p.flags & cflags::HAS_CODE_DEFAULTS != 0)
            .any(|p| code_props(&p.props, &p.static_props))
    {
        cflag |= cflags::HAS_CODE_DEFAULTS;
    }
    let magic = build_magic(&methods);
    let internal = if parent
        .as_ref()
        .is_some_and(|p| p.internal == InternalKind::Throwable)
    {
        InternalKind::Throwable
    } else {
        InternalKind::None
    };
    let _ = is_anon;
    let hooks = parent.as_ref().and_then(|p| p.hooks.clone());
    Class {
        // (The declaration's string: the class order is compared with it.)
        lc_name: decl.lc_name.clone(),
        name,
        flags: cflag,
        parent,
        interfaces,
        traits,
        consts,
        const_map,
        props,
        prop_map,
        static_props,
        static_map,
        methods,
        method_order,
        reflection_methods: std::cell::OnceCell::new(),
        declared_in: std::cell::Cell::new(0),
        implicit_abstract: std::cell::OnceCell::new(),
        magic,
        defaults: crate::class::ResetCell::new(None),
        defaults_at: Cell::default(),
        new_with: Cell::new(0),
        defaults_last: Cell::new(false),
        update: std::cell::OnceCell::new(),
        backing: decl.backing,
        cases_at: Cell::new(0),
        enum_cases: crate::class::ResetCell::new(NameMap::default()),
        decl: Some(decl.clone()),
        internal,
        attributes: decl.attributes.clone(),
        filename: Some(decl.filename.clone()),
        line_start: decl.line_start,
        line_end: decl.line_end,
        doc_comment: decl.doc_comment.clone(),
        linked: Cell::new(true),
        hooks,
    }
}

/// Calls `f` with `name` lower-cased (ASCII, as the class table keys
/// names), in a buffer on the stack when it is short: a class lookup by
/// name ([`Vm::lookup_class`], [`Vm::find_class`]) on a hit allocated
/// two buffers (the lower-case copy and the string made of it) for a
/// key the table is searched by as bytes.
pub(crate) fn with_lc<R>(name: &[u8], f: impl FnOnce(&[u8]) -> R) -> R {
    let mut buf = [std::mem::MaybeUninit::<u8>::uninit(); 128];
    match buf.get_mut(..name.len()) {
        Some(lc) => f(lower_into(name, lc)),
        None => f(&name.to_ascii_lowercase()),
    }
}

/// `name` lower-cased (ASCII) into `out`, eight bytes at a time. (One copy
/// of it for every caller of [`with_lc`], in the CPU's code cache too.)
#[inline(never)]
fn lower_into<'b>(name: &[u8], out: &'b mut [std::mem::MaybeUninit<u8>]) -> &'b [u8] {
    /// The letters `A` to `Z` of a word's bytes with bit 5 set.
    #[inline(always)]
    #[allow(clippy::inline_always)] // the loop's body
    fn lower_word(w: u64) -> u64 {
        const ONES: u64 = 0x0101_0101_0101_0101;
        let low = w & (0x7f * ONES);
        // Bit 7 of each byte: at or above `A`, and not above `Z`.
        let from_a = low + (0x80 - 0x41) * ONES;
        let past_z = low + (0x80 - 0x5b) * ONES;
        w | (((from_a & !past_z & !w) & (0x80 * ONES)) >> 2)
    }
    assert_eq!(name.len(), out.len());
    let (words, rest) = name.as_chunks::<8>();
    let (out_words, out_rest) = out.as_chunks_mut::<8>();
    for (w, o) in words.iter().zip(out_words) {
        *o = lower_word(u64::from_ne_bytes(*w))
            .to_ne_bytes()
            .map(std::mem::MaybeUninit::new);
    }
    for (c, o) in rest.iter().zip(out_rest) {
        o.write(c.to_ascii_lowercase());
    }
    // SAFETY: every byte of `out` was written: it is as long as `name`.
    unsafe { &*(std::ptr::from_ref::<[std::mem::MaybeUninit<u8>]>(out) as *const [u8]) }
}

#[cfg(test)]
mod with_lc_tests {
    /// Every byte value at every place of a word and of its rest, and names
    /// at the ends of the stack buffer.
    #[test]
    fn lowers_as_ascii_lowercase() {
        for c in 0..=255u8 {
            for i in 0..11 {
                let mut name = *b"Ab@[`{Zz\\x9";
                name[i] = c;
                super::with_lc(&name, |lc| assert_eq!(lc, name.to_ascii_lowercase()));
            }
        }
        // `is_valid_class_name`: every byte, at every place of names of
        // every length up to three words.
        for c in 0..=255u8 {
            let ok = c.is_ascii_alphanumeric() || c == b'_' || c == b'\\' || c >= 0x80;
            for n in 1..=48 {
                for i in 0..n {
                    let mut name = vec![b'a'; n];
                    name[i] = c;
                    assert_eq!(super::is_valid_class_name(&name), ok, "{c} at {i} of {n}");
                }
            }
        }
        assert!(!super::is_valid_class_name(b""));
        for n in [0, 7, 8, 127, 128, 129, 300] {
            let name = b"Name\\Space_\xC3X".repeat(30)[..n].to_vec();
            super::with_lc(&name, |lc| assert_eq!(lc, name.to_ascii_lowercase()));
        }
    }
}

// ---------------------------------------------------------------------
// Linked classes kept across requests (php-src's inheritance cache,
// `zend_inheritance_cache_get` / `zend_inheritance_cache_add` in
// Zend/zend_inheritance.c, and the early binding of a cached script's
// classes in `zend_accel_load_script`).
//
// A class declaration of a script the opcache holds is the same
// `ClassDecl` in every request, and linking it gives the same class
// whenever every class the link looked up is the same one again: the
// parent, the interfaces and traits, and whatever the variance checks
// consulted. A link is kept only when it did nothing else a program can
// see: nothing was reported, no value was evaluated, no class waited for
// another. The classes a link autoloaded for its variance checks are kept
// ones themselves (so none of them depends on the class), and are
// autoloaded again before the kept class is handed out, as
// `zend_accel_inheritance_cache_get` does (ext/opcache/ZendAccelerator.c).
// The next request
// that declares the same declaration with the same classes behind every
// looked-up name gets the kept class back, with what linking leaves in it
// (its own static properties' and constants' values, its defaults) put
// back, and the interfaces' `interface_gets_implemented` hooks run again
// as linking runs them. A class is handed out once per request: while it
// is in use, its declaration is linked afresh.
// ---------------------------------------------------------------------

/// The most classes a [`LinkedEntry::usual`] link depends on.
const USUAL_DEPS: usize = 16;

/// A kept link.
///
/// A warm page declares hundreds of classes from links like this one, and
/// each was checked name by name: a string, a place of the class table and
/// a class to read for every class it was linked with, none of them in the
/// CPU's cache. What the usual link needs comes first here, in one cache
/// line, two with more than five classes to look for
/// ([`Vm::hand_out_kept`]); the rest is for the others.
#[repr(C, align(64))]
struct LinkedEntry {
    cls: Rc<Class>,
    /// The class's `lc_name`, its hash and its `name`'s.
    lc: ZStr,
    lc_hash: u64,
    name_hash: u64,
    /// The request the class was last handed out in.
    epoch: Cell<u64>,
    /// The class's number ([`ClassTable::mark_kept`]).
    ///
    /// [`ClassTable::mark_kept`]: crate::class_table::ClassTable::mark_kept
    number: u32,
    /// Whether the link holds, and the dependency fetch before it has
    /// nothing to do or to report, when the classes of `deps` are all
    /// declared ([`usual_deps`]).
    usual: Cell<bool>,
    /// Whether the class can be bound early whenever they are.
    early: Cell<Early>,
    dep_count: Cell<u8>,
    /// Whether the class may differ from `fresh` by more than evaluated
    /// defaults: always for one with other things to put back than its
    /// static properties ([`FreshState::is_plain`]), else once a VM was
    /// dropped, perhaps without the end of its request, which puts these
    /// back ([`crate::reset::Written`]).
    stale: Cell<bool>,
    /// The VM whose run-time caches hold the class's address
    /// ([`crate::kept_cache::KeptCaches::class_handed_out`]).
    held_by: Cell<u32>,
    /// Which of the declaration's dependencies ([`ClassDecl::dependencies`],
    /// a bit for each) are internal classes, there in every request.
    always: u16,
    /// The numbers of the kept classes the link was made with, and early
    /// binding asked for: first those of the declaration's dependencies, in
    /// their order. (A number of a kept class has 16 bits:
    /// [`KEPT_NUMBERS`].)
    deps: [Cell<u16>; USUAL_DEPS],
    /// The declaration (held: it points here, see [`KeptSlot`]).
    decl: Rc<ClassDecl>,
    /// Whether the class was linked in the thread's kept heap: it goes when
    /// opcache's scripts are given up ([`give_up_links`]).
    apart: bool,
    log: LinkLog,
    /// What linking left in the class's own mutable state.
    fresh: FreshState,
}

/// What [`Vm::can_early_bind`] said of a kept link's declaration.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Early {
    /// Not asked yet with its lookups recorded.
    Unknown,
    /// Yes, going by the classes of [`LinkedEntry::deps`] only.
    Yes,
    /// Asked each time.
    Ask,
}

impl LinkedEntry {
    /// Keeps the link of `decl` for the next requests, in the place of an
    /// earlier one. `usual` are its dependencies when it is a usual one
    /// (`deps` and `always`).
    fn keep(
        decl: &Rc<ClassDecl>,
        cls: &Rc<Class>,
        log: LinkLog,
        fresh: FreshState,
        usual: Option<(&[u32], u16)>,
    ) {
        let number = NEXT_NUMBER.with(|n| {
            let number = n.get();
            if number < KEPT_NUMBERS {
                n.set(number + 1);
            }
            number
        });
        let entry = Rc::new(LinkedEntry {
            cls: cls.clone(),
            lc: cls.lc_name.clone(),
            lc_hash: cls.lc_name.hash_value(),
            name_hash: cls.name.hash_value(),
            epoch: Cell::new(EPOCH.with(Cell::get)),
            number,
            usual: Cell::new(false),
            early: Cell::new(Early::Unknown),
            dep_count: Cell::new(0),
            stale: Cell::new(!fresh.is_plain()),
            deps: std::array::from_fn(|_| Cell::new(0)),
            held_by: Cell::new(0),
            always: usual.map_or(0, |(_, always)| always),
            decl: decl.clone(),
            apart: php_memlimit::in_kept(),
            log,
            fresh,
        });
        entry.usual.set(
            number < KEPT_NUMBERS
                && usual.is_some_and(|(deps, _)| deps.iter().all(|&d| entry.add_dep(d))),
        );
        decl.kept.0.set(Some(NonNull::from(&*entry)));
        // (Released once the table is no longer borrowed.)
        let old = LINKED.with(|l| {
            let key = Rc::as_ptr(decl) as usize;
            php_memlimit::lasting(|| l.borrow_mut().insert(key, entry))
        });
        drop(old);
    }

    /// Puts back what an earlier request changed of the class: nothing for
    /// most, which the class's own first cache line tells.
    #[inline]
    fn refresh(&self) {
        let cls = &*self.cls;
        // (Defaults that do not last go at the end of their request; a VM
        // dropped without that end leaves them. `defaults_raw` is null
        // exactly when there are none.)
        let evaluated = !cls.defaults_raw().0.is_null() && !cls.defaults_last.get();
        if evaluated || self.stale.get() {
            self.fresh.restore(cls);
            self.stale.set(!self.fresh.is_plain());
        }
    }

    /// The numbers of the classes the link depends on.
    #[inline]
    fn deps(&self) -> impl Iterator<Item = u32> + '_ {
        self.deps
            .iter()
            .take(usize::from(self.dep_count.get()))
            .map(|d| u32::from(d.get()))
    }

    /// The number of the declaration's dependency `i`, of a usual link;
    /// `None` when it is an internal class.
    #[inline]
    fn direct_dep(&self, i: usize) -> Option<u32> {
        // (A usual link's declaration has no more of them than there are
        // bits: `usual_deps`.)
        let bit = 1_u16 << i;
        if self.always & bit != 0 {
            return None;
        }
        let internal = (self.always & (bit - 1)).count_ones() as usize;
        self.deps.get(i - internal).map(|d| u32::from(d.get()))
    }

    /// Adds a class the link depends on; `false` when there is no room.
    fn add_dep(&self, number: u32) -> bool {
        if self.deps().any(|d| d == number) {
            return true;
        }
        let n = self.dep_count.get();
        let (Some(place), Ok(number)) = (self.deps.get(usize::from(n)), u16::try_from(number))
        else {
            return false;
        };
        place.set(number);
        self.dep_count.set(n + 1);
        true
    }

    /// Whether a script still holds the declaration. The link itself does
    /// twice, by its class too ([`Vm::link_class_cached`] keeps no link of
    /// another declaration).
    fn is_of_a_script(&self) -> bool {
        Rc::strong_count(&self.decl) > 2
    }
}

impl Drop for LinkedEntry {
    fn drop(&mut self) {
        // (An entry another one replaced is not pointed at any more.)
        let slot = &self.decl.kept.0;
        if slot.get() == Some(NonNull::from(&*self)) {
            slot.set(None);
        }
    }
}

/// A declaration's kept link, which the thread's table [`LINKED`] owns.
#[derive(Default)]
pub(crate) struct KeptSlot(Cell<Option<NonNull<LinkedEntry>>>);

impl KeptSlot {
    /// Whether the declaration has a kept link.
    pub(crate) fn is_some(&self) -> bool {
        self.0.get().is_some()
    }

    /// Where the slot, the kept link and its class are in memory, once
    /// there is a link: to be asked for ahead of a declaration, not read.
    pub(crate) fn addresses(&self) -> Option<[*const u8; 3]> {
        let e = self.entry()?;
        Some([
            std::ptr::from_ref(self).cast(),
            std::ptr::from_ref(e).cast(),
            Rc::as_ptr(&e.cls).cast(),
        ])
    }

    /// The kept link, unless its class was emptied ([`forget_links`]).
    #[inline]
    fn entry(&self) -> Option<&LinkedEntry> {
        // SAFETY: the entry is live: the table that owns it is the thread's,
        // as the declaration is (an `Rc`'s), and leaks it or clears this
        // slot before it frees it (`Drop for LinkedEntry`). It frees one
        // when the declaration is linked anew and when a request or a VM
        // ends; nobody holds the reference across these.
        let e = unsafe { self.0.get()?.as_ref() };
        (e.epoch.get() >= FIRST_EPOCH.with(Cell::get)).then_some(e)
    }
}

impl Clone for KeptSlot {
    /// A copied declaration is another one, with no kept link.
    fn clone(&self) -> Self {
        KeptSlot::default()
    }
}

impl std::fmt::Debug for KeptSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "KeptSlot({})", self.0.get().is_some())
    }
}

/// Notes that a declaration table with classes went (a script compiled
/// again, the opcache reset, an `eval()`): some kept link may be of a
/// declaration no script holds any more ([`end_request`]).
pub(crate) fn note_decls_gone() {
    // (Perhaps at thread exit.)
    let _ = DECLS_GONE.try_with(|g| g.set(true));
}

/// The names looked up (lower case), each with the class it found, if any.
/// (Weak: a class that is gone keeps its address, so no other class is
/// taken for it.)
type Lookups = Vec<(ZStr, Option<Weak<Class>>)>;

/// The classes a link consulted.
#[derive(Default)]
struct LinkLog {
    /// Every name looked up.
    lookups: Lookups,
    /// The classes a variance check relied on (`track_class_dependency`),
    /// in that order: the name asked for, which a loader is given, and the
    /// class's own in lower case.
    deps: Vec<(ZStr, ZStr)>,
    /// Whether `lookups` has every class of `deps` (set when the link is
    /// kept).
    deps_looked_up: bool,
}

/// How a lookup is known to find the same class again.
enum Dep {
    /// An internal class by its own name: it is there in every request.
    Always,
    /// A kept class by its own name: when the class of this number is in
    /// the table.
    Kept(u32),
}

/// What the lookup of `lc`, which found `found`, depends on; `None` when
/// the name has to be looked up again to tell (nothing was found, the name
/// is an alias's, the class is not a kept one).
fn usual_dep(lc: &ZStr, found: Option<&Weak<Class>>) -> Option<Dep> {
    let c = found?.upgrade()?;
    if c.lc_name != *lc {
        return None;
    }
    if c.flags & cflags::INTERNAL != 0 {
        return Some(Dep::Always);
    }
    let e = c.decl.as_ref()?.kept.entry()?;
    (Rc::ptr_eq(&e.cls, &c) && e.number < KEPT_NUMBERS).then_some(Dep::Kept(e.number))
}

/// The classes the link `cls` of `decl` depends on, when with them declared
/// again the declaration is only handing the class out: every lookup is a
/// [`usual_dep`], the names the dependency fetch asks for among them; no
/// trait is deprecated, which that fetch reports, and no interface has a
/// hook to run ([`Vm::reuse_linked_class`]). `log` is all the link looked
/// up. The numbers of the kept ones, the declaration's own dependencies
/// first, and which of these are internal ([`LinkedEntry::always`]).
fn usual_deps(decl: &ClassDecl, cls: &Class, log: &LinkLog) -> Option<(Vec<u32>, u16)> {
    if !log.deps_looked_up
        || interface_hooks(cls)
        || cls.traits.iter().any(|t| {
            t.attributes
                .iter()
                .any(|a| a.name.eq_ignore_ascii_case(b"Deprecated"))
        })
    {
        return None;
    }
    let (mut deps, mut always) = (Vec::new(), 0_u16);
    for (i, n) in decl.dependencies().enumerate() {
        let n = n.as_bytes();
        let n = n.strip_prefix(b"\\").unwrap_or(n);
        let (lc, found) = log
            .lookups
            .iter()
            .find(|(lc, found)| found.is_some() && lc.as_bytes().eq_ignore_ascii_case(n))?;
        match usual_dep(lc, found.as_ref())? {
            _ if i >= USUAL_DEPS => return None,
            Dep::Always => always |= 1 << i,
            // (A trait used twice: the places would not be the names'.)
            Dep::Kept(number) if deps.contains(&number) => return None,
            Dep::Kept(number) => deps.push(number),
        }
    }
    // (One listed already is left out by `LinkedEntry::add_dep`.)
    for (lc, found) in &log.lookups {
        if let Dep::Kept(number) = usual_dep(lc, found.as_ref())? {
            deps.push(number);
        }
    }
    Some((deps, always))
}

/// Whether an interface of `cls` has an `interface_gets_implemented` hook
/// to run when the class is declared.
fn interface_hooks(cls: &Class) -> bool {
    !cls.is_interface()
        && cls.interfaces.iter().any(|i| {
            i.hooks
                .as_ref()
                .is_some_and(|h| h.interface_gets_implemented.is_some())
        })
}

/// Leave to bind a declaration early ([`Vm::early_bind_asked`]), with the
/// lookups the answer went by when they are to be kept.
pub(crate) struct EarlyAsked(Option<Lookups>);

impl EarlyAsked {
    /// Keeps the answer with the link of `decl`, which was then bound: the
    /// same classes give the same answer, which goes by nothing else.
    pub(crate) fn keep(self, decl: &ClassDecl) {
        let (Some(lookups), Some(e)) = (self.0, decl.kept.entry()) else {
            return;
        };
        let known = lookups
            .iter()
            .all(|(lc, found)| match usual_dep(lc, found.as_ref()) {
                Some(Dep::Always) => true,
                Some(Dep::Kept(number)) => e.add_dep(number),
                None => false,
            });
        e.early.set(if known { Early::Yes } else { Early::Ask });
    }
}

/// What came of [`Vm::hand_out`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum HandOut {
    /// The class is declared.
    Done,
    /// Nothing changed: it would be, but for classes it was linked with
    /// that are not known to be declared.
    Missing,
    /// Nothing changed.
    No,
}

/// What a declaration's [`KeptSlot`] has for it.
enum KeptLink {
    Hit(Rc<Class>),
    /// A kept link that needs these classes loaded first.
    Needs(Vec<ZStr>),
    Miss,
}

/// The recording of a link set aside while a class loader runs: what the
/// loader looks up is not the link's, and the classes it declares have
/// recordings of their own.
struct SuspendedLink(Option<(Option<LinkLog>, bool)>);

impl SuspendedLink {
    fn begin() -> Self {
        SuspendedLink(LOGGING.with(|g| g.replace(false)).then(|| {
            (
                LOOKUP_LOG.with(|l| l.borrow_mut().take()),
                LINK_IMPURE.with(Cell::get),
            )
        }))
    }

    /// Goes on recording.
    fn end(self) {
        if let Some((log, impure)) = self.0 {
            LOOKUP_LOG.with(|l| *l.borrow_mut() = log);
            LINK_IMPURE.with(|i| i.set(impure));
            LOGGING.with(|g| g.set(true));
        }
    }
}

/// The values a freshly linked class starts a request with, in the state
/// it owns (shared cells of a parent or trait belong to that class).
struct FreshState {
    statics: Vec<FreshStatic>,
    /// The own constants linking did not evaluate. (An evaluated one never
    /// changes again: a request leaves nothing in it to put back.)
    consts: Vec<Rc<ClassConst>>,
    defaults: Option<Vec<Value>>,
    /// Whether the class is an enum, the only user class with cases.
    is_enum: bool,
    /// Its trait methods' copies (`zend_add_trait_method`) that declare
    /// static variables: its own code. The others hold nothing between
    /// calls, and a class
    /// using a few traits has dozens of them, each two objects to look at.
    trait_methods: Vec<Rc<crate::func::UserFunction>>,
}

/// An own static property as linking left it.
struct FreshStatic {
    cell: Rc<RefCell<Value>>,
    value: Value,
    initialized: Rc<crate::class::StaticState>,
    was_initialized: bool,
}

impl FreshState {
    /// The state of `cls` right after its link; `None` when it holds a
    /// value that cannot be put back as it was (an object, a reference).
    fn take(cls: &Rc<Class>) -> Option<FreshState> {
        fn plain(v: &Value) -> bool {
            !v.ty_in(
                php_runtime::tymask::OBJECT
                    | php_runtime::tymask::REFERENCE
                    | php_runtime::tymask::RESOURCE,
            )
        }
        let shared_cell = |cell: &Rc<RefCell<Value>>| {
            cls.parent
                .iter()
                .chain(cls.traits.iter())
                .any(|p| p.static_props.iter().any(|sp| Rc::ptr_eq(&sp.cell, cell)))
        };
        let mut statics = Vec::new();
        for sp in &cls.static_props {
            if shared_cell(&sp.cell) {
                continue;
            }
            let v = sp.cell.borrow().clone();
            if !plain(&v) {
                return None;
            }
            statics.push(FreshStatic {
                cell: sp.cell.clone(),
                value: v,
                initialized: sp.initialized.clone(),
                was_initialized: sp.initialized.get(),
            });
        }
        let shared_const = |k: &Rc<ClassConst>| {
            cls.parent
                .iter()
                .chain(cls.interfaces.iter())
                .chain(cls.traits.iter())
                .any(|p| p.consts.iter().any(|c| Rc::ptr_eq(c, k)))
        };
        let mut consts = Vec::new();
        for k in &cls.consts {
            if shared_const(k) {
                continue;
            }
            // Whether the constant was evaluated when the class was
            // linked, not its value: a copy kept here would be one more
            // holder of a constant's array, which `debug_zval_dump()`
            // shows (php-src: the `zend_class_constant` and the fetched
            // temporary, nothing else). An evaluated constant never
            // changes again, so there is nothing to put back for it.
            let evaluated = {
                let v = k.value.borrow();
                if v.as_ref().is_some_and(|v| !plain(v)) || k.evaluating.get() {
                    return None;
                }
                v.is_some()
            };
            consts.push((k.clone(), evaluated));
        }
        let defaults = cls.defaults.borrow().clone();
        if defaults
            .iter()
            .flatten()
            .filter(|v| v.is_def())
            .any(|v| !plain(v))
            || !cls.enum_cases.borrow().is_empty()
        {
            return None;
        }
        // What the link left is the fresh state [`FreshState::restore`]
        // puts back.
        for (k, _) in &consts {
            k.value.mark_fresh();
        }
        cls.defaults.mark_fresh();
        cls.enum_cases.mark_fresh();
        let trait_methods = cls
            .methods
            .values()
            .filter(|m| {
                m.flags & flags::FROM_TRAIT != 0 && std::ptr::eq(m.scope.as_ptr(), &raw const **cls)
            })
            .filter_map(|m| match &m.func {
                Func::User(u) => (u.code.num_statics != 0).then(|| u.clone()),
                Func::Builtin(_) => None,
            })
            .collect();
        Some(FreshState {
            statics,
            consts: consts
                .into_iter()
                .filter(|(_, evaluated)| !evaluated)
                .map(|(k, _)| k)
                .collect(),
            defaults,
            is_enum: cls.is_enum(),
            trait_methods,
        })
    }

    /// Whether [`FreshState::restore`] has nothing to look at but static
    /// properties, left as every request's end leaves them
    /// ([`crate::reset::Written`]), and evaluated defaults.
    fn is_plain(&self) -> bool {
        self.statics
            .iter()
            .all(|s| !s.was_initialized && s.value.is_undef())
            && self.consts.is_empty()
            && self.defaults.is_none()
            && !self.is_enum
            && self.trait_methods.is_empty()
    }

    #[inline(never)]
    fn restore(&self, cls: &Class) {
        for st in &self.statics {
            *st.cell.borrow_mut() = st.value.clone();
            st.initialized.set(st.was_initialized);
        }
        // Only what a request wrote since: an untouched class keeps its
        // pages shared with the php-fpm master (see `ResetCell`).
        for k in &self.consts {
            // One the request evaluated is evaluated again by the next.
            k.value.restore_with(|| None);
            if k.evaluating.get() {
                k.evaluating.set(false);
            }
        }
        // (Linked without defaults and not written since, it has none.)
        if (self.defaults.is_some() || cls.defaults.is_dirty()) && !cls.defaults_last.get() {
            cls.defaults.restore_with(|| self.defaults.clone());
            cls.sync_defaults_raw();
        }
        if self.is_enum {
            cls.enum_cases.restore_with(NameMap::default);
        }
        // Its trait methods' static variables start the request empty, as a
        // unit's functions' do (`CompiledUnit::clear_runtime_caches`; the
        // run-time caches start every request empty by themselves).
        for u in &self.trait_methods {
            if u.code.was_used() {
                u.code.clear_mark();
                u.statics.clear();
            }
        }
    }
}

thread_local! {
    /// Kept links by declaration address. (Asked through the declaration:
    /// [`KeptSlot`].)
    static LINKED: RefCell<rustc_hash::FxHashMap<usize, Rc<LinkedEntry>>> =
        RefCell::new(rustc_hash::FxHashMap::default());
    /// The number of the next kept class.
    static NEXT_NUMBER: Cell<u32> = const { Cell::new(0) };
    /// Whether a declaration table went since the kept links were last
    /// gone through ([`note_decls_gone`]).
    static DECLS_GONE: Cell<bool> = const { Cell::new(false) };
    /// The links handed out last before this request are not to be used
    /// ([`forget_links`]).
    static FIRST_EPOCH: Cell<u64> = const { Cell::new(0) };
    /// The lookups of the link being recorded, when one is.
    static LOOKUP_LOG: RefCell<Option<LinkLog>> = const { RefCell::new(None) };
    /// Whether [`LOOKUP_LOG`] records (read on every class lookup).
    static LOGGING: Cell<bool> = const { Cell::new(false) };
    /// Set by whatever makes the link being recorded unfit to keep.
    static LINK_IMPURE: Cell<bool> = const { Cell::new(false) };
    /// The current request's number ([`end_request`]).
    static EPOCH: Cell<u64> = const { Cell::new(1) };
}

/// The current request's number: what a cache of class lookups
/// ([`crate::class::AttrClassCache`]) is valid for.
pub(crate) fn request_epoch() -> u64 {
    EPOCH.with(Cell::get)
}

/// Whether class lookups are being recorded for a link (a cached lookup
/// would escape the record).
pub(crate) fn lookups_logged() -> bool {
    LOGGING.with(Cell::get)
}

/// Records a class lookup of the link being recorded.
#[inline]
fn note_lookup(lc: &[u8], found: Option<&Rc<Class>>) {
    if LOGGING.with(Cell::get) {
        note_lookup_slow(lc, found);
    }
}

/// Whether class-lookup logging runs: a fast path that answers a lookup
/// without [`note_lookup`] keeps out of it while the log is on.
pub(crate) fn logging_enabled() -> bool {
    LOGGING.with(Cell::get)
}

#[cold]
fn note_lookup_slow(lc: &[u8], found: Option<&Rc<Class>>) {
    LOOKUP_LOG.with(|l| {
        if let Some(log) = l.borrow_mut().as_mut() {
            match log.lookups.iter_mut().find(|(n, _)| n.as_bytes() == lc) {
                // (Perhaps autoloaded since it was first asked for.)
                Some((_, was @ None)) => *was = found.map(Rc::downgrade),
                Some(_) => {}
                None => log.lookups.push((
                    found
                        .filter(|c| c.lc_name.as_bytes() == lc)
                        .map_or_else(|| ZStr::from(lc), |c| c.lc_name.clone()),
                    found.map(Rc::downgrade),
                )),
            }
        }
    });
}

/// `track_class_dependency`: a variance check of the class `linking` relied
/// on the class `name` names. A link that relies on a class that is not a
/// kept link itself (as one that waits for this class) is not kept.
#[inline]
pub(crate) fn track_class_dependency(linking: &Rc<Class>, found: Option<&Rc<Class>>, name: &ZStr) {
    if LOGGING.with(Cell::get) {
        track_class_dependency_slow(linking, found, name);
    }
}

#[cold]
fn track_class_dependency_slow(linking: &Rc<Class>, found: Option<&Rc<Class>>, name: &ZStr) {
    let decl = match found {
        Some(c) if Rc::ptr_eq(c, linking) || c.flags & cflags::INTERNAL != 0 => return,
        Some(c) => c
            .decl
            .as_ref()
            .filter(|d| d.kept.entry().is_some_and(|e| Rc::ptr_eq(&e.cls, c))),
        None => None,
    };
    let Some(decl) = decl else {
        LINK_IMPURE.with(|i| i.set(true));
        return;
    };
    LOOKUP_LOG.with(|l| {
        if let Some(log) = l.borrow_mut().as_mut() {
            if !log.deps.iter().any(|(n, _)| n == name) {
                log.deps.push((name.clone(), decl.lc_name.clone()));
            }
        }
    });
}

thread_local! {
    /// Hoisted class declarations (by `Rc` pointer) that did not bind when
    /// their file was included and hold their place in
    /// [`Vm::class_order`] until their statement declares them; with that
    /// place, which may have moved since.
    static ORDER_PLACEHOLDERS: RefCell<Vec<(usize, usize)>> =
        const { RefCell::new(Vec::new()) };
}

/// Notes that the hoisted declaration `key` has a placeholder in the
/// declaration order, at `at`.
pub(crate) fn note_order_placeholder(key: usize, at: usize) {
    ORDER_PLACEHOLDERS.with(|p| p.borrow_mut().push((key, at)));
}

/// Where the placeholder of the declaration `key` was put, if it had one
/// (which is forgotten).
fn take_order_placeholder(key: usize) -> Option<usize> {
    ORDER_PLACEHOLDERS.with(|p| {
        let mut p = p.borrow_mut();
        let i = p.iter().position(|&(k, _)| k == key)?;
        Some(p.swap_remove(i).1)
    })
}

/// Requests between two sweeps of the kept links that nothing asked for.
const SWEEP_EVERY: u64 = 256;

/// Ends the request for the kept links ([`Vm::request_reset`]): every
/// kept class may be handed out again, and the links of declarations no
/// script holds any more (a script compiled again, the opcache reset) are
/// dropped. That looks at two objects a link, so it is done only after a
/// declaration table went ([`note_decls_gone`]), and once in a while for a
/// declaration something else held longer than its script.
pub(crate) fn end_request() {
    ORDER_PLACEHOLDERS.with(|p| p.borrow_mut().clear());
    let epoch = EPOCH.with(|e| {
        e.set(e.get() + 1);
        e.get()
    });
    if DECLS_GONE.with(|g| g.replace(false)) || epoch.is_multiple_of(SWEEP_EVERY) {
        LINKED.with(|l| l.borrow_mut().retain(|_, e| e.is_of_a_script()));
    }
}

/// The classes linked and kept, for the check that a restart leaves nothing.
#[cfg(debug_assertions)]
pub(crate) fn linked_classes() -> Vec<std::rc::Weak<Class>> {
    LINKED.with(|l| l.borrow().values().map(|e| Rc::downgrade(&e.cls)).collect())
}

/// Drops the kept links of opcache's scripts, which are given up
/// ([`Vm::give_up_scripts`]).
pub(crate) fn give_up_links() {
    // (Released once the table is no longer borrowed.)
    let gone: Vec<Rc<LinkedEntry>> = LINKED.with(|l| {
        let mut l = l.borrow_mut();
        let of_scripts = l.extract_if(|_, e| e.apart || !e.is_of_a_script());
        of_scripts.map(|(_, e)| e).collect()
    });
    drop(gone);
}

/// Leaks this thread's kept links: [`Vm::discard`], for a process that
/// exits next (their classes are emptied there; dropping the table at
/// thread exit only freed memory).
pub(crate) fn forget_links() {
    let _ = LINKED.try_with(|l| {
        if let Ok(mut l) = l.try_borrow_mut() {
            std::mem::forget(std::mem::take(&mut *l));
        }
    });
    // Their declarations still point at them.
    let next = EPOCH.with(|e| {
        e.set(e.get() + 1);
        e.get()
    });
    FIRST_EPOCH.with(|f| f.set(next));
}

/// The last field of a [`Vm`]: when the VM is dropped, the kept links of
/// the declarations no script holds any more go with it, as
/// [`end_request`] drops them between requests. (Without it a VM dropped
/// without a request reset left its classes, their methods and closures
/// alive in this thread's table until the next request of another VM.)
#[derive(Debug, Default)]
pub(crate) struct LinkedGuard;

impl Drop for LinkedGuard {
    fn drop(&mut self) {
        // The thread's table may be gone already when the VM is dropped at
        // thread exit.
        let _ = LINKED.try_with(|l| {
            if let Ok(mut l) = l.try_borrow_mut() {
                l.retain(|_, e| {
                    // (What the VM's last request wrote may still be there.)
                    e.stale.set(true);
                    e.is_of_a_script()
                });
            }
        });
    }
}

/// Stops recording lookups however the link ends.
struct RecordingGuard;

impl Drop for RecordingGuard {
    fn drop(&mut self) {
        LOGGING.with(|g| g.set(false));
    }
}

impl Vm {
    /// The kept link of `decl`, when every class it looked up is the same
    /// one now and the class is not in use (see the section comment).
    fn reuse_linked_class(
        &mut self,
        decl: &Rc<ClassDecl>,
        guard: &mut Option<LinkingGuard>,
    ) -> VmResult<Option<(Rc<Class>, Recorded)>> {
        // (At any depth: a class declared while another one fetches its
        // dependencies, as C asks its inheritance cache for it then too.)
        let mut kept = self.kept_link(decl);
        if let KeptLink::Needs(names) = &kept {
            for n in names {
                match self.lookup_class(n) {
                    Ok(Some(_)) => {}
                    Ok(None) => return Ok(None),
                    Err(Throw::Exception(e)) => {
                        // (As [`Vm::load_delayed_classes`] reports it.)
                        let message = self.to_zstr(&Value::Object(e))?;
                        return Err(self.fatal(&format!(
                            "During inheritance of {}, while autoloading {n}: Uncaught {message}",
                            decl.name
                        )));
                    }
                    Err(t) => return Err(t),
                }
            }
            kept = self.kept_link(decl);
        }
        let KeptLink::Hit(cls) = kept else {
            return Ok(None);
        };
        // `do_implement_interface`'s hooks, as linking runs them: with the
        // class unlinked (not found by name, not autoloaded). Without a
        // hook there is nothing to run, and the guard's clones of the
        // declaration would write its count (copying its page into a
        // php-fpm worker that inherited the kept link).
        if !interface_hooks(&cls) {
            return Ok(Some((cls, Vec::new())));
        }
        // (What they report is recorded with the class, as linking
        // records it: [`Vm::link_error`].)
        let recorded = RecordedErrors::begin(decl.filename.clone(), Vec::new());
        {
            if guard.is_none() {
                *guard = Some(LinkingGuard::enter(decl));
            }
            for iface in cls.interfaces.clone() {
                if let Some(f) = iface
                    .hooks
                    .as_ref()
                    .and_then(|h| h.interface_gets_implemented)
                {
                    f(self, &cls)?;
                }
            }
        }
        Ok(Some((cls, recorded.finish())))
    }

    /// The kept link of `decl` as the class table stands: taken for this
    /// request when every class it looked up is there and the same.
    fn kept_link(&self, decl: &Rc<ClassDecl>) -> KeptLink {
        let epoch = EPOCH.with(Cell::get);
        let Some(e) = decl.kept.entry().filter(|e| e.epoch.get() != epoch) else {
            return KeptLink::Miss;
        };
        if !(e.usual.get() && self.classes.all_kept_here(e.deps())) {
            if let Some(other) = self.kept_link_by_name(e) {
                return other;
            }
        }
        e.epoch.set(epoch);
        e.refresh();
        self.kept_caches.class_handed_out(&e.cls, &e.held_by);
        KeptLink::Hit(e.cls.clone())
    }

    /// What there is to do before the kept link `e` holds, every name it
    /// looked up asked for again; `None` when it holds.
    fn kept_link_by_name(&self, e: &LinkedEntry) -> Option<KeptLink> {
        // (A class it only looked at may be missing now: like C, the
        // link asks for those it relied on.)
        let mut all_there = e.log.deps_looked_up;
        for (lc, was) in &e.log.lookups {
            match (self.classes.get(lc), was) {
                (Some(c), Some(w)) if std::ptr::eq(w.as_ptr(), Rc::as_ptr(c)) => {}
                (Some(_), _) => return Some(KeptLink::Miss),
                (None, Some(_)) => all_there = false,
                (None, None) => {}
            }
        }
        if all_there {
            return None;
        }
        let needs: Vec<ZStr> = e
            .log
            .deps
            .iter()
            .filter(|(_, lc)| !self.classes.contains_key(lc))
            .map(|(n, _)| n.clone())
            .collect();
        (!needs.is_empty()).then_some(KeptLink::Needs(needs))
    }

    /// [`Vm::hand_out_kept`], the class bound to its declaration
    /// ([`Vm::bound_decls`]). The caller knows that `decl` is not bound yet.
    pub(crate) fn declare_kept(&mut self, decl: &Rc<ClassDecl>, early: bool) -> Option<Rc<Class>> {
        if !self.hand_out_kept(decl, early) {
            return None;
        }
        let cls = decl.kept.entry()?.cls.clone();
        self.bound_decls
            .insert(Rc::as_ptr(decl) as usize, cls.clone());
        Some(cls)
    }

    /// Declares the class of `decl` from its kept link in one step, when
    /// that is all there is to do: the classes the link depends on are
    /// known to be declared ([`LinkedEntry::usual`]), the class was not
    /// handed out in this request yet and its name is free. `false`, with
    /// nothing changed, leaves it to [`Vm::declare_class`]'s every case.
    /// For a binding before the file runs (`early`), only a class known to
    /// allow it. The class is not bound to its declaration: for a caller
    /// that runs its statement now, or has nothing else to run.
    #[inline]
    pub(crate) fn hand_out_kept(&mut self, decl: &ClassDecl, early: bool) -> bool {
        matches!(self.hand_out(decl, early), HandOut::Done)
    }

    /// [`Vm::hand_out_kept`], telling when it is only for classes that are
    /// not declared yet that it was not done.
    #[inline(never)]
    pub(crate) fn hand_out(&mut self, decl: &ClassDecl, early: bool) -> HandOut {
        let Some(e) = decl.kept.entry() else {
            return HandOut::No;
        };
        // (Its count is written below.)
        php_runtime::hint::prefetch(Rc::as_ptr(&e.cls));
        let epoch = EPOCH.with(Cell::get);
        if !e.usual.get()
            || (early && e.early.get() != Early::Yes)
            || e.epoch.get() == epoch
            // (A lookup not made would be missing from the record; an
            // observer is told of the class.)
            || LOGGING.with(Cell::get)
            || self.observer.enabled
        {
            return HandOut::No;
        }
        if !self.classes.all_kept_here(e.deps()) {
            return HandOut::Missing;
        }
        if !self
            .classes
            .insert_kept(&e.lc, e.lc_hash, e.name_hash, &e.cls, e.number)
        {
            return HandOut::No;
        }
        // As [`Vm::kept_link`] and [`Vm::register_class`].
        e.epoch.set(epoch);
        e.refresh();
        self.kept_caches.class_handed_out(&e.cls, &e.held_by);
        self.class_order.push(e.lc.clone());
        crate::builtins::info::note_new_class(&e.lc);
        HandOut::Done
    }

    /// Leave to bind `decl` early ([`Vm::can_early_bind`]). The first time
    /// it is asked for a kept link, what it looks up is recorded, for
    /// [`EarlyAsked::keep`].
    pub(crate) fn early_bind_asked(&self, decl: &ClassDecl) -> Option<EarlyAsked> {
        let record = !LOGGING.with(Cell::get)
            && decl
                .kept
                .entry()
                .is_some_and(|e| e.usual.get() && e.early.get() == Early::Unknown);
        if !record {
            return self.can_early_bind(decl).then_some(EarlyAsked(None));
        }
        LOOKUP_LOG.with(|l| *l.borrow_mut() = Some(LinkLog::default()));
        LOGGING.with(|g| g.set(true));
        let recording = RecordingGuard;
        let can = self.can_early_bind(decl);
        drop(recording);
        let log = LOOKUP_LOG
            .with(|l| l.borrow_mut().take())
            .unwrap_or_default();
        can.then_some(EarlyAsked(Some(log.lookups)))
    }

    /// [`Vm::link_class`], keeping the result for the next requests when
    /// the link may be reused (see the section comment).
    fn link_class_cached(
        &mut self,
        decl: &Rc<ClassDecl>,
        is_anon: bool,
        guard: Option<LinkingGuard>,
    ) -> VmResult<(Rc<Class>, Recorded)> {
        // (At any depth, unless another link is being recorded: the
        // dependency fetch ran the loaders before the recording starts.)
        if LOGGING.with(Cell::get) {
            return self.link_class(decl, is_anon, guard);
        }
        crate::kept_heap::of_a_script(|| self.link_class_to_keep(decl, is_anon, guard))
    }

    /// [`Vm::link_class_cached`] of a link that is recorded. (What code of
    /// scripts it runs, loaders and error handlers, runs in
    /// [`php_memlimit::lasting`].)
    fn link_class_to_keep(
        &mut self,
        decl: &Rc<ClassDecl>,
        is_anon: bool,
        guard: Option<LinkingGuard>,
    ) -> VmResult<(Rc<Class>, Recorded)> {
        LINK_IMPURE.with(|i| i.set(false));
        LOOKUP_LOG.with(|l| *l.borrow_mut() = Some(LinkLog::default()));
        LOGGING.with(|g| g.set(true));
        let recording = RecordingGuard;
        let r = self.link_class(decl, is_anon, guard);
        drop(recording);
        let mut log = LOOKUP_LOG
            .with(|l| l.borrow_mut().take())
            .unwrap_or_default();
        let (cls, recorded) = r?;
        let keep = recorded.is_empty()
            && !LINK_IMPURE.with(Cell::get)
            && self
                .classes
                .get(&cls.lc_name)
                .is_none_or(|c| Rc::ptr_eq(c, &cls))
            && cls.decl.as_ref().is_some_and(|d| Rc::ptr_eq(d, decl));
        // (Found or not, its own name is no dependency.)
        log.lookups.retain(|(lc, _)| *lc != cls.lc_name);
        log.deps_looked_up = log
            .deps
            .iter()
            .all(|(_, dep)| log.lookups.iter().any(|(lc, c)| lc == dep && c.is_some()));
        let usual = if keep {
            usual_deps(decl, &cls, &log)
        } else {
            None
        };
        // (An internal class is there in every request, the same one; an
        // alias a request gave it is not.)
        log.lookups.retain(|(lc, c)| {
            c.as_ref()
                .and_then(Weak::upgrade)
                .is_none_or(|c| c.flags & cflags::INTERNAL == 0 || c.lc_name != *lc)
        });
        if keep {
            if let Some(fresh) = FreshState::take(&cls) {
                let usual = usual.as_ref().map(|(deps, always)| (&deps[..], *always));
                LinkedEntry::keep(decl, &cls, log, fresh, usual);
            }
        }
        Ok((cls, recorded))
    }
}

/// The constant table's key for the global constant `name`
/// (`zend_register_constant()`, `Zend/zend_constants.c)`: the namespace
/// part, everything before the last backslash, lowercased; the constant's
/// own name keeps its case. Borrowed when `name` is already its own key.
pub(crate) fn constant_key(name: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    match name.iter().rposition(|&c| c == b'\\') {
        Some(p) if name[..p].iter().any(u8::is_ascii_uppercase) => {
            let mut k = name[..p].to_ascii_lowercase();
            k.extend_from_slice(&name[p..]);
            std::borrow::Cow::Owned(k)
        }
        _ => std::borrow::Cow::Borrowed(name),
    }
}

/// The constant table's key for `name` as an owned [`ZStr`]:
/// [`constant_key`], cloned when `name` is already its own key.
pub(crate) fn constant_table_key(name: &ZStr) -> ZStr {
    match constant_key(name.as_bytes()) {
        std::borrow::Cow::Owned(k) => ZStr::from(k),
        std::borrow::Cow::Borrowed(_) => name.clone(),
    }
}
