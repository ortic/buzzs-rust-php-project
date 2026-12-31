// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! The functions of a unit, and the parameters and return types of the others,
//! once for all processes (`zend_persist_op_array_ex` of
//! `ext/opcache/zend_persist.c`).
//!
//! The first who reads an image writes them to a block of the segment as
//! they are in memory, with all they point to, and everybody uses them
//! there. Nothing is counted in the block and nothing in it changes: what a
//! type would find out later, its lower-cased names, is made with it, and
//! the classes it took are the thread's ([`crate::taken`]). The block goes
//! as the functions' ops do ([`super::body`]).

use super::body::OpArraySlot;
use super::for_all::InImage;
use crate::class::ConstExpr;
use crate::few::{Few, One};
use crate::fun::{LAST_FOR_ALL, UNCOUNTED_ALIGN};
use crate::func::{CallShape, ClosureUse, Fun, Handle, Statics, UserFunction};
use crate::opcode::{Code, DeclTable, OpArray, ParamInfo, StaticVarDecl};
use crate::taken::Number;
use crate::types::{ClassRef, ClassRefs, TypeDecl, TypeMember};
use crate::zend_opcode::Blocks;
use php_runtime::string::{append_uncounted_block, zstr_from_uncounted, INLINE_MAX};
use php_runtime::{Kind, Value, ZArray, ZStr};
use rustc_hash::FxHashMap;
use std::cell::{Cell, OnceCell};
use std::ptr::{self, NonNull};

/// The lists a unit's functions name by their numbers.
#[derive(Clone, Debug, Default)]
pub(super) struct Lists {
    /// Those [`can_be_shared`] holds for.
    pub(super) params: Few<Few<ParamInfo>>,
    pub(super) returns: Few<One<TypeDecl>>,
    /// Those [`function_can_be_shared`] holds for, with these parameters and
    /// return types.
    pub(super) functions: Few<Fun>,
}

/// Whether nothing is in the list but strings and plain values: no code of
/// this process, nor an attribute, which remembers its class.
pub(super) fn can_be_shared(params: &[ParamInfo]) -> bool {
    params.iter().all(|p| {
        p.attributes.is_empty()
            && match p.default_expr.as_deref() {
                None => true,
                Some(ConstExpr::Value(v)) => is_plain(v),
                Some(_) => false,
            }
    })
}

/// Whether `v` has nothing of this process but strings.
fn is_plain(v: &Value) -> bool {
    match v.kind() {
        Kind::Array(a) => a.is_empty(),
        kind => matches!(
            kind,
            Kind::Undef | Kind::Null | Kind::Bool(_) | Kind::Int(_) | Kind::Float(_) | Kind::Str(_)
        ),
    }
}

/// Whether the same holds for a function with all it declares. (Classes are
/// each process's own.)
pub(super) fn function_can_be_shared(f: &UserFunction) -> bool {
    let code: &Code = &f.code;
    let (data, decls): (&OpArray, &DeclTable) = (code, &code.decls);
    let returns = |t: &Option<One<TypeDecl>>| t.as_ref().map(|t| ptr::from_ref(&**t));
    f.attributes.is_empty()
        && can_be_shared(&f.params)
        && !code.is_trait_copy()
        && decls.classes.is_empty()
        && decls.const_attributes.is_empty()
        && decls.closure_starts.is_empty()
        && decls.anon_class_starts.is_empty()
        && data
            .static_vars
            .iter()
            .all(|s| s.init.as_ref().is_none_or(is_plain))
        && code
            .zend
            .look(|oa| {
                oa.decls
                    .as_ref()
                    .is_none_or(|d| Handle::ptr_eq(d, &data.decls))
                    && oa.arg_info.as_ptr() == f.params.as_ptr()
                    && returns(&oa.return_type) == returns(&f.return_type)
                    && (oa.statics_of.is_null() || ptr::eq(oa.statics_of, f))
            })
            .unwrap_or(true)
        && decls.functions.iter().all(|g| function_can_be_shared(g))
}

impl Lists {
    /// Those [`share`](Self::share) put at `block`.
    ///
    /// # Safety
    /// They are there, and stay for as long as one of them is looked at.
    pub(super) unsafe fn at(block: NonNull<u8>) -> Lists {
        // SAFETY: the block begins with them.
        unsafe { block.cast::<Lists>().as_ref() }.clone()
    }

    /// These lists where every process that reads the image at `key` of the
    /// segment's `generation` finds them. `None` when there is no room.
    pub(super) fn share(&self, generation: i64, key: usize, memory: Blocks) -> Option<Lists> {
        // (All of them are left in the image that is read.)
        let left = |f: &Fun| !f.code.zend.is_set() || f.code.zend.stored(|_| ()).is_some();
        if !self.functions.iter().all(left) {
            return None;
        }
        // (Before the block: of this generation, or there will be none.)
        let functions = match u32::try_from(self.functions.len()).ok()? {
            0 => 0,
            n => (memory.functions)(n).filter(|first| first + n - 1 <= LAST_FOR_ALL)?,
        };
        let mut counted = Parts::new(None, None, memory);
        let _ = counted.lists(self, key, 1);
        let there = (memory.share)(generation, key, counted.size, &mut |to| {
            assert!(
                to.addr().get().is_multiple_of(UNCOUNTED_ALIGN),
                "a block's place"
            );
            let mut parts = Parts::new(Some(to), (memory.numbers)(counted.numbers), memory);
            let lists = parts.lists(self, key, functions);
            assert_eq!(parts.size, counted.size, "the parts of a block");
            // SAFETY: the start of the block, which `Parts::new` left free.
            unsafe { to.cast::<Lists>().write(lists) };
        })?;
        // SAFETY: just written, or by another process before.
        Some(unsafe { Lists::at(there) })
    }
}

/// The bytes from one function of a block to the next.
const STRIDE: usize = size_of::<UserFunction>().next_multiple_of(UNCOUNTED_ALIGN);

/// Where what is only counted would lie: its handle is dropped, not looked at.
fn nowhere<T>() -> NonNull<T> {
    #[repr(align(16))]
    struct Aligned;
    const { assert!(align_of::<Aligned>() == UNCOUNTED_ALIGN && align_of::<T>() <= 16) };
    NonNull::<Aligned>::dangling().cast()
}

/// The parts of a block one after the other. The same steps are done twice:
/// without a place they only count, and what they return is empty.
struct Parts<'a> {
    to: Option<NonNull<u8>>,
    size: usize,
    memory: Blocks,
    /// The first of the numbers for the types that name a class, and how
    /// many are taken.
    first: Option<u32>,
    numbers: u32,
    /// The strings that are in the block.
    strings: FxHashMap<&'a [u8], ZStr>,
    /// What most types have: no class, or one.
    no_class: Option<One<ClassRefs>>,
    one_class: Option<Few<TypeMember>>,
    /// Where the functions are, and which each is, by its address before.
    functions: Option<NonNull<u8>>,
    place: FxHashMap<*const UserFunction, usize>,
    /// The parameters and return types in the block, by their addresses before.
    params: FxHashMap<*const ParamInfo, Few<ParamInfo>>,
    returns: FxHashMap<*const TypeDecl, One<TypeDecl>>,
    /// What a function without declarations of its own has.
    nothing: Option<Handle<DeclTable>>,
}

impl<'a> Parts<'a> {
    fn new(to: Option<NonNull<u8>>, first: Option<u32>, memory: Blocks) -> Self {
        Parts {
            to,
            size: size_of::<Lists>(),
            memory,
            first,
            numbers: 0,
            strings: FxHashMap::default(),
            no_class: None,
            one_class: None,
            functions: None,
            place: FxHashMap::default(),
            params: FxHashMap::default(),
            returns: FxHashMap::default(),
            nothing: None,
        }
    }

    /// The next `size` bytes.
    fn room(&mut self, size: usize) -> Option<NonNull<u8>> {
        let at = self.size;
        self.size += size.next_multiple_of(8);
        // SAFETY: the block has as many bytes as the first round counted.
        self.to.map(|to| unsafe { to.add(at) })
    }

    fn list<T>(&mut self, of: &'a [T], part: impl Fn(&mut Self, &'a T) -> T) -> Few<T> {
        if of.is_empty() {
            return Few::new();
        }
        let room = self.room(Few::<T>::size(of.len()));
        let parts = of.iter().map(|t| part(self, t));
        if let Some(to) = room {
            // SAFETY: room for as many, 8-byte aligned as the block is, which
            // stays as long as the lists are used.
            unsafe { Few::write_to(to, parts) }
        } else {
            parts.for_each(drop);
            Few::new()
        }
    }

    fn one<T>(&mut self, of: &'a T, part: impl Fn(&mut Self, &'a T) -> T) -> One<T> {
        let list = self.list(std::slice::from_ref(of), part);
        // SAFETY: a list of one, or, while the parts are counted, one that
        // is thrown away.
        unsafe { One::of(list) }
    }

    fn string(&mut self, s: &'a ZStr) -> ZStr {
        if s.is_same_at(&self.memory.same) {
            return s.clone();
        }
        let bytes = s.as_bytes();
        if bytes.len() <= INLINE_MAX {
            // (In the word.)
            return ZStr::intern(bytes);
        }
        if let Some(there) = self.strings.get(bytes) {
            return there.clone();
        }
        let mut block = Vec::new();
        append_uncounted_block(&mut block, bytes, s.is_valid_utf8());
        let copy = match self.room(block.len()) {
            // SAFETY: room for the block, 8-byte aligned; its string is at
            // the next byte.
            Some(to) => unsafe {
                ptr::copy_nonoverlapping(block.as_ptr(), to.as_ptr(), block.len());
                zstr_from_uncounted(to.add(1).as_ptr())
            },
            None => ZStr::default(),
        };
        self.strings.insert(bytes, copy.clone());
        copy
    }

    /// `size` bytes at a place for what has a handle.
    fn aligned_room(&mut self, size: usize) -> Option<NonNull<u8>> {
        self.size = self.size.next_multiple_of(UNCOUNTED_ALIGN);
        self.room(size)
    }

    /// The handle of what `make` makes.
    fn held<T>(&mut self, make: impl FnOnce(&mut Self) -> T) -> Handle<T> {
        let it = make(self);
        let at = if let Some(to) = self.aligned_room(size_of::<T>()) {
            // SAFETY: room for it, aligned.
            unsafe { to.cast::<T>().write(it) };
            to.cast()
        } else {
            std::mem::forget(it);
            nowhere()
        };
        // SAFETY: it stays as long as the block's parts are used; or it is
        // only counted, and the handle thrown away.
        unsafe { Handle::uncounted(at) }
    }

    fn lists(&mut self, of: &'a Lists, image: usize, first: u32) -> Lists {
        let params = self.list(&of.params, |s, l| s.list(l, Self::param));
        let returns = self.list(&of.returns, |s, t| s.one(&**t, Self::ty));
        // (Both lists are empty while the parts are counted.)
        self.params = (of.params.iter().map(|l| l.as_ptr()))
            .zip(params.iter().cloned())
            .collect();
        self.returns = (of.returns.iter().map(|t| ptr::from_ref(&**t)))
            .zip(returns.iter().cloned())
            .collect();
        self.place = of.functions.iter().map(Fun::as_ptr).zip(0..).collect();
        self.functions = self.aligned_room(STRIDE * of.functions.len());
        for ((f, at), number) in of.functions.iter().zip(0..).zip(first..) {
            let it = self.function(f, image, number);
            if let Some(functions) = self.functions {
                // SAFETY: room for as many, aligned.
                unsafe { functions.add(STRIDE * at).cast::<UserFunction>().write(it) };
            } else {
                std::mem::forget(it);
            }
        }
        Lists {
            params,
            returns,
            functions: self.list(&of.functions, |s, f| s.place_of(f)),
        }
    }

    /// The handle of one of the block's functions, written or not yet.
    fn place_of(&self, f: &Fun) -> Fun {
        self.placed(f)
    }

    fn placed(&self, f: &UserFunction) -> Fun {
        let at = self.place[&ptr::from_ref(f)];
        // SAFETY: as in `held`.
        unsafe {
            Handle::uncounted(match self.functions {
                Some(functions) => functions.add(STRIDE * at).cast(),
                None => nowhere(),
            })
        }
    }

    /// `f`, one [`function_can_be_shared`] holds for, with `number`.
    fn function(&mut self, f: &'a UserFunction, image: usize, number: u32) -> UserFunction {
        let me = Fun::into_raw(self.placed(f));
        let returns = f.return_type.as_ref();
        UserFunction {
            code: self.held(|s| s.code(f, me, image)),
            uses: self.list(&f.uses, |s, u| ClosureUse {
                name: s.string(&u.name),
                by_ref: u.by_ref,
                parent_cv: u.parent_cv,
                cv: u.cv,
                implicit: u.implicit,
            }),
            flags: f.flags,
            call_shape: CallShape::for_all(f, number),
            required: f.required,
            line_start: f.line_start,
            name: self.string(&f.name),
            params: self
                .params
                .get(&f.params.as_ptr())
                .cloned()
                .unwrap_or_default(),
            return_type: returns.and_then(|t| self.returns.get(&ptr::from_ref(&**t)).cloned()),
            doc_comment: f.doc_comment.as_ref().map(|c| self.string(c)),
            own_statics: Statics::default(),
            class_name: f.class_name.as_ref().map(|c| self.string(c)),
            attributes: Few::new(),
            hook_prop: f.hook_prop.as_ref().map(|p| self.string(p)),
            line_end: f.line_end,
            held_by: Cell::default(),
        }
    }

    fn code(&mut self, f: &'a UserFunction, me: *const UserFunction, image: usize) -> Code {
        let code: &'a Code = &f.code;
        let zend = code.zend.stored(|stored| {
            let there = InImage {
                function: me,
                image,
                at: stored.at,
                len: stored.len,
                decls: stored.shared.decls.is_some(),
                statics: !stored.statics_of.is_null(),
            };
            let there = Handle::into_raw(self.held(|_| there)).cast_mut();
            // SAFETY: not null; in the block as the code is.
            unsafe { OpArraySlot::for_all(NonNull::new_unchecked(there)) }
        });
        let data = self.held(|s| s.op_array(code));
        Code::for_all(data, zend.unwrap_or_default())
    }

    fn op_array(&mut self, of: &'a OpArray) -> OpArray {
        OpArray {
            cv_names: self.list(&of.cv_names, Self::string),
            num_statics: of.num_statics,
            static_vars: self.list(&of.static_vars, |s, v| StaticVarDecl {
                name: s.string(&v.name),
                init: v.init.as_ref().map(|v| s.plain(v)),
            }),
            filename: self.string(&of.filename),
            strict_types: of.strict_types,
            decls: self.table(&of.decls),
            cv_index: OnceCell::from(None),
        }
    }

    fn table(&mut self, of: &'a DeclTable) -> Handle<DeclTable> {
        if of.functions.is_empty() {
            if self.nothing.is_none() {
                self.nothing = Some(self.held(|_| DeclTable::default()));
            }
            return self.nothing.clone().unwrap_or_default();
        }
        self.held(|s| {
            let table = DeclTable::default();
            table
                .functions
                .set(s.list(&of.functions, |s, f| s.place_of(f)));
            table
        })
    }

    fn param(&mut self, p: &'a ParamInfo) -> ParamInfo {
        ParamInfo {
            name: self.string(&p.name),
            by_ref: p.by_ref,
            variadic: p.variadic,
            ty: p.ty.as_ref().map(|t| self.ty(t)),
            has_default: p.has_default,
            default_text: p.default_text.as_ref().map(|t| self.string(t)),
            promote: p.promote,
            sensitive: p.sensitive,
            default_expr: p.default_expr.as_ref().map(|e| self.one(&**e, Self::value)),
            doc_comment: p.doc_comment.as_ref().map(|c| self.string(c)),
            attributes: Few::new(),
        }
    }

    /// A value [`can_be_shared`] lets through.
    fn value(&mut self, e: &'a ConstExpr) -> ConstExpr {
        let ConstExpr::Value(v) = e else {
            unreachable!("code in a shared list");
        };
        ConstExpr::Value(self.plain(v))
    }

    /// One [`is_plain`] holds for.
    fn plain(&mut self, v: &'a Value) -> Value {
        match v.kind() {
            Kind::Str(s) => Value::Str(self.string(s)),
            Kind::Array(_) => Value::Array(ZArray::new()),
            _ => v.clone(),
        }
    }

    fn ty(&mut self, ty: &'a TypeDecl) -> TypeDecl {
        let taken = if ty.has_classes() {
            self.numbers += 1;
            Number::of_shared(self.first.map(|n| n + self.numbers - 1))
        } else {
            Number::of_shared(None)
        };
        TypeDecl {
            mask: ty.mask,
            taken,
            classes: self.list(&ty.classes, Self::string),
            intersections: self.list(&ty.intersections, |s, g| s.list(g, Self::string)),
            members: self.members(&ty.members),
            lc_cache: OnceCell::from(self.class_refs(ty)),
        }
    }

    fn members(&mut self, of: &'a [TypeMember]) -> Few<TypeMember> {
        if *of != [TypeMember::Class(0)] {
            return self.list(of, |_, m| m.clone());
        }
        if self.one_class.is_none() {
            self.one_class = Some(self.list(of, |_, m| m.clone()));
        }
        self.one_class.clone().unwrap_or_default()
    }

    fn class_refs(&mut self, ty: &'a TypeDecl) -> One<ClassRefs> {
        if let Some(refs) = self.no_class.as_ref().filter(|_| !ty.has_classes()) {
            return refs.clone();
        }
        let refs = self.one(ty.class_refs(), |s, r| ClassRefs {
            classes: s.list(&r.classes, Self::class_ref),
            intersections: s.list(&r.intersections, |s, g| s.list(g, Self::class_ref)),
        });
        if !ty.has_classes() {
            self.no_class = Some(refs.clone());
        }
        refs
    }

    fn class_ref(&mut self, r: &'a ClassRef) -> ClassRef {
        match r {
            ClassRef::Named(name) => ClassRef::Named(self.string(name)),
            ClassRef::Scope => ClassRef::Scope,
            ClassRef::Parent => ClassRef::Parent,
        }
    }
}
