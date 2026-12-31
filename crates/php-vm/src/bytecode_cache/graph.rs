// buzzs-rust-php-project - Copyright (c) 2026 git001 (Aleks)
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Cache encoding of a whole [`CompiledUnit`]: functions, op arrays,
//! classes and declaration tables, with the identity of every shared
//! `Rc` preserved.
//!
//! Each shared object is written once, at its first use, and referred to
//! by id afterwards (the `zend_shared_alloc_get_xlat_entry` translation
//! table of `zend_file_cache_serialize`). Ids are assigned in first-use
//! order on both sides: the encoder numbers an object before writing its
//! body, the decoder reserves the slot before reading it, so nested
//! objects get the same ids. Declaration tables are the exception: as in
//! [`crate::persistence`]'s `ImageBuilder`, a table is created empty at
//! its first use and filled after the unit's main code, so a function
//! whose table lists functions cannot recurse into itself.
//!
//! A code's op array on C's ops, when it has one, is stored with it
//! (opcache keeps C's op arrays with the persistent script): its ops as
//! `pass_two` left them and its literals, each op given its handler again
//! when it is read back.
//!
//! Runtime-only state (call caches, linked-class `Weak`s, static
//! variable slots, the decoded tape, the lazy call shape, C's op arrays'
//! run-time caches) is not stored; a decoded unit starts with all of it
//! empty, as a freshly compiled one.
//!
//! ref: `ext/opcache/zend_file_cache.c` (`zend_file_cache_serialize_op_array`,
//! `zend_file_cache_serialize_class`, `zend_file_cache_serialize_func`)

use super::body::{Bodies, Body, Shared, SharedImage, Stored};
use super::codec::{prealloc, Codec, DResult, DecodeError, EResult, EncodeError, Reader, Writer};
use super::for_all::Lease;
use super::lists::{can_be_shared, function_can_be_shared, Lists};
use crate::class::{
    AttributeInfo, AttributeSource, ClassDecl, ClassKind, ConstDecl, ConstExpr, MethodDecl,
    PropDecl, PropHooks, TraitRule,
};
use crate::compiler::CompiledUnit;
use crate::few::{Few, One};
use crate::func::{ClosureUse, Fun, Handle, UserFunction};
use crate::opcode::{Code, DeclTable, OpArray, ParamInfo};
use crate::persistence::{PersistentDeclarations, PreloadInfo};
use crate::types::{TypeDecl, TypeMember};
use crate::zend_compile::TryCatch;
use crate::zend_execute::OpArray as ZendOpArray;
use crate::zend_op::ZendOp;
use crate::zend_opcode::{LiveRange, OpBlock};
use php_runtime::{Owned, Value, ZStr};
use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;

/// The id of a table without declarations.
const NO_DECLARATIONS: u32 = u32::MAX;

/// The id of no return type.
const NO_TYPE: u32 = u32::MAX;

const NO_LIST: DecodeError = DecodeError("no such list");

/// The longest run-time cache of an op array that is cached: past what any
/// script has, and small enough to allocate for a damaged image.
const MAX_CACHE_SLOTS: u32 = 1 << 24;

/// Shared objects already written, by the address of their `Rc`, with
/// the id they were given.
#[derive(Default)]
struct Ids {
    map: rustc_hash::FxHashMap<usize, u32>,
    next: u32,
}

impl Ids {
    /// The id of `ptr` and whether it is new (its body must be written).
    fn get<T: ?Sized>(&mut self, ptr: *const T) -> (u32, bool) {
        let key = ptr.cast::<()>() as usize;
        if let Some(&id) = self.map.get(&key) {
            return (id, false);
        }
        let id = self.next;
        self.next += 1;
        self.map.insert(key, id);
        (id, true)
    }
}

/// Writes a compiled unit.
struct Encoder<'w> {
    w: &'w mut Writer,
    functions: Ids,
    code: Ids,
    classes: Ids,
    hooks: Ids,
    attr_lists: Ids,
    /// A function's parameters, which its op array's `arg_info` shares: the
    /// lists that are written where they are first named.
    param_lists: Ids,
    /// Those written after all else ([`super::lists`]), the return types too.
    plain_lists: Ids,
    params: Vec<Few<ParamInfo>>,
    return_types: Ids,
    returns: Vec<One<TypeDecl>>,
    tables: Ids,
    /// Tables referenced but not yet written.
    pending: Vec<(u32, crate::func::Handle<DeclTable>)>,
    /// The functions written after all else, too: those all processes can
    /// read once ([`super::lists`]).
    apart_ids: Ids,
    apart: Vec<Fun>,
    /// Where each code's op array is written.
    bodies: Bodies,
}

impl<'w> Encoder<'w> {
    fn new(w: &'w mut Writer) -> Self {
        Encoder {
            w,
            functions: Ids::default(),
            code: Ids::default(),
            classes: Ids::default(),
            hooks: Ids::default(),
            attr_lists: Ids::default(),
            param_lists: Ids::default(),
            plain_lists: Ids::default(),
            params: Vec::new(),
            return_types: Ids::default(),
            returns: Vec::new(),
            tables: Ids::default(),
            pending: Vec::new(),
            apart_ids: Ids::default(),
            apart: Vec::new(),
            bodies: Bodies::default(),
        }
    }

    /// A preload image: the declarations a preload script made and the
    /// units it compiled, sharing one set of ids so that the identity of
    /// a function or class listed in a table and in the image survives.
    fn declarations(&mut self, d: &PersistentDeclarations) -> EResult {
        self.w.count(d.functions.len());
        for (name, f) in &d.functions {
            self.w.zstr(name);
            self.function(f)?;
        }
        self.w.count(d.classes.len());
        for c in &d.classes {
            self.class(c)?;
        }
        d.install_order.encode(self.w)?;
        d.aliases.encode(self.w)?;
        self.w.count(d.units.len());
        for unit in &d.units {
            self.unit(unit)?;
        }
        let mut halts: Vec<_> = d.halt_offsets.iter().collect();
        halts.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
        self.w.count(halts.len());
        for (file, offset) in halts {
            self.w.zstr(file);
            self.w.i64(*offset);
        }
        d.info.functions.encode(self.w)?;
        d.info.classes.encode(self.w)?;
        d.info.scripts.encode(self.w)?;
        self.tables()
    }

    fn table(&mut self, table: &crate::func::Handle<DeclTable>) {
        // Most functions declare nothing (`num_dynamic_func_defs`).
        if table.functions.is_empty()
            && table.classes.is_empty()
            && table.const_attributes.is_empty()
        {
            self.w.u32(NO_DECLARATIONS);
            return;
        }
        let (id, new) = self.tables.get(crate::func::Handle::as_ptr(table));
        self.w.u32(id);
        if new {
            self.pending.push((id, table.clone()));
        }
    }

    fn expr(&mut self, expr: &ConstExpr) -> EResult {
        match expr {
            ConstExpr::Value(v) => {
                self.w.u8(0);
                v.encode(self.w)
            }
            // Only an internal class has one, and its value is the same
            // in every process.
            ConstExpr::Native(f) => {
                self.w.u8(0);
                f().encode(self.w)
            }
            ConstExpr::Code(code) => {
                self.w.u8(1);
                self.code(code)
            }
        }
    }

    fn opt_expr(&mut self, expr: Option<&ConstExpr>) -> EResult {
        match expr {
            None => {
                self.w.u8(0);
                Ok(())
            }
            Some(e) => {
                self.w.u8(1);
                self.expr(e)
            }
        }
    }

    fn attributes(&mut self, attrs: &[AttributeInfo]) -> EResult {
        self.w.count(attrs.len());
        for a in attrs {
            self.w.zstr(&a.name);
            self.w.count(a.args.len());
            for (name, value) in &a.args {
                name.encode(self.w)?;
                self.expr(value)?;
            }
            self.w.u32(a.line);
            self.w.bool(a.strict);
            match a.source.as_deref() {
                None => self.w.u8(0),
                Some(AttributeSource { namespace, args }) => {
                    self.w.u8(1);
                    self.w.zstr(namespace);
                    args.encode(self.w)?;
                }
            }
        }
        Ok(())
    }

    fn attr_list(&mut self, attrs: &Rc<Vec<AttributeInfo>>) -> EResult {
        let (id, new) = self.attr_lists.get(Rc::as_ptr(attrs));
        self.w.u32(id);
        if new {
            self.attributes(attrs)?;
        }
        Ok(())
    }

    fn params(&mut self, params: &Few<ParamInfo>) -> EResult {
        let plain = can_be_shared(params);
        self.w.bool(plain);
        let lists = if plain {
            &mut self.plain_lists
        } else {
            &mut self.param_lists
        };
        let (id, new) = lists.get(params.as_ptr());
        self.w.u32(id);
        match (new, plain) {
            (false, _) => Ok(()),
            (true, true) => {
                self.params.push(params.clone());
                Ok(())
            }
            (true, false) => self.param_list(params),
        }
    }

    fn return_type(&mut self, ty: Option<&One<TypeDecl>>) {
        let Some(ty) = ty else {
            self.w.u32(NO_TYPE);
            return;
        };
        let (id, new) = self.return_types.get(&raw const **ty);
        self.w.u32(id);
        if new {
            self.returns.push(ty.clone());
        }
    }

    /// What [`Decoder::lists`] reads first: the lists named so far, and where
    /// they begin.
    fn lists(&mut self) -> EResult {
        let small = |at: usize| u32::try_from(at).map_err(|_| EncodeError("too long"));
        let functions = small(self.w.body().len())?;
        // (One can name more of them.)
        let mut next = 0;
        while let Some(f) = self.apart.get(next).cloned() {
            self.w.u8(1);
            self.function_apart(&f)?;
            next += 1;
        }
        self.w.u8(0);
        let lists = small(self.w.body().len())?;
        let params = std::mem::take(&mut self.params);
        self.w.count(params.len());
        params.iter().try_for_each(|l| self.param_list(l))?;
        std::mem::take(&mut self.returns).encode(self.w)?;
        self.w.u32(functions);
        self.w.u32(lists);
        Ok(())
    }

    /// A function [`function_can_be_shared`] holds for, with its code: what
    /// it has names nothing but lists, functions like it and strings.
    fn function_apart(&mut self, f: &Fun) -> EResult {
        self.w.zstr(&f.name);
        self.params(&f.params)?;
        self.return_type(f.return_type.as_ref());
        self.w.u32(f.required);
        self.w.u32(f.flags);
        self.w.u32(f.line_start);
        self.w.u32(f.line_end);
        f.doc_comment.encode(self.w)?;
        f.uses.encode(self.w)?;
        f.class_name.encode(self.w)?;
        f.hook_prop.encode(self.w)?;
        let data: &OpArray = &f.code;
        data.cv_names.encode(self.w)?;
        self.w.u32(data.num_statics);
        data.static_vars.encode(self.w)?;
        self.w.zstr(&data.filename);
        self.w.bool(data.strict_types);
        self.w.count(data.decls.functions.len());
        for g in data.decls.functions.iter() {
            self.function(g)?;
        }
        let written = f.code.zend.look(|oa| {
            self.w.u8(1);
            self.w.bool(oa.decls.is_some());
            self.w.bool(!oa.statics_of.is_null());
            self.zend_body(oa)
        });
        if let Some(body) = written.transpose()? {
            self.bodies.note(&f.code, body.start, body.len());
        } else {
            self.w.u8(0);
        }
        Ok(())
    }

    fn param_list(&mut self, params: &[ParamInfo]) -> EResult {
        self.w.count(params.len());
        for p in params.iter() {
            self.w.zstr(&p.name);
            self.w.bool(p.by_ref);
            self.w.bool(p.variadic);
            p.ty.encode(self.w)?;
            self.w.bool(p.has_default);
            p.default_text.encode(self.w)?;
            self.w.u32(p.promote);
            self.w.bool(p.sensitive);
            self.opt_expr(p.default_expr.as_deref())?;
            p.doc_comment.encode(self.w)?;
            self.attributes(&p.attributes)?;
        }
        Ok(())
    }

    fn code(&mut self, code: &crate::func::Handle<Code>) -> EResult {
        let (id, new) = self.code.get(crate::func::Handle::as_ptr(code));
        self.w.u32(id);
        if !new {
            return Ok(());
        }
        // Every field, so a new one is a compile error here until it is
        // encoded (or named as a run-time cache, rebuilt empty on decode).
        // The run-time caches are the thread's (`Code`), not encoded.
        let data: &OpArray = code;
        let OpArray {
            cv_names,
            num_statics,
            static_vars,
            filename,
            strict_types,
            decls,
            cv_index: _,
        } = data;
        cv_names.encode(self.w)?;
        self.w.u32(*num_statics);
        static_vars.encode(self.w)?;
        self.w.zstr(filename);
        self.w.bool(*strict_types);
        self.table(decls);
        // Its op array on C's ops, which opcache keeps with the script.
        let written = code.zend.look(|oa| {
            self.w.u8(1);
            self.zend_op_array(oa)
        });
        if let Some(body) = written.transpose()? {
            self.bodies.note(code, body.start, body.len());
        } else {
            self.w.u8(0);
        }
        Ok(())
    }

    /// An op array on C's ops (`zend_file_cache_serialize_op_array`): its
    /// ops as `pass_two` left them, without their handlers (each is set
    /// again when it is read back, as `zend_file_cache_unserialize_op_array`
    /// sets them), its literals with their `Z_EXTRA`, and its tables. What a
    /// request fills in (the run-time cache, the scope found) is not stored;
    /// a closure's copy, made when the closure is, is never kept. The place
    /// in the body of what it does not share with the unit.
    fn zend_op_array(&mut self, oa: &ZendOpArray) -> EResult<std::ops::Range<usize>> {
        match &oa.decls {
            None => self.w.u8(0),
            Some(table) => {
                self.w.u8(1);
                self.table(table);
            }
        }
        self.params(&oa.arg_info)?;
        self.return_type(oa.return_type.as_ref());
        // Its static variables are those of the function whose code this
        // is (`static_variables_ptr`), found again when that is read back.
        self.w.bool(!oa.statics_of.is_null());
        self.zend_body(oa)
    }

    /// The rest of it, which names nothing of the unit but strings: it can be
    /// left where it is until the function runs ([`super::body`]).
    #[allow(clippy::too_many_lines)] // one field after the other
    fn zend_body(&mut self, oa: &ZendOpArray) -> EResult<std::ops::Range<usize>> {
        // Every field, so a new one is a compile error here until it is
        // encoded (or named as request state).
        let ZendOpArray {
            ty,
            block,
            vars,
            last_var,
            t,
            filename,
            function_name,
            num_args,
            required_num_args,
            cache,
            cache_epoch: _,
            kept_from,
            try_catch,
            live_range,
            decls: _,
            scope_lc,
            arg_info: _,
            has_type_hints,
            return_type: _,
            scope_ptr: _,
            closure_data,
            closure_obj,
            lambdas: _,
            return_mask,
            static_variables,
            ref_args,
            statics_of: _,
            fn_flags,
            strict_types,
            returns_ref,
            code_scope: _,
        } = oa;
        if !closure_data.is_null() || *closure_obj != 0 {
            return Err(EncodeError("a closure's op array in compiled data"));
        }
        // What the reader would refuse is refused here: the process that has
        // the image reads an op array long after it took the script, when it
        // can no longer compile it instead.
        if *ty != crate::zend_execute::ZEND_USER_FUNCTION
            || vars.len() != *last_var as usize
            || !zend_ops_in_range(
                block.ops(),
                block.literals(),
                *last_var,
                *t,
                try_catch,
                live_range,
            )
        {
            return Err(EncodeError("a C op out of its op array"));
        }
        self.w.sized(|w| {
            w.u8(*ty);
            let ops = block.ops();
            w.count(ops.len());
            w.records(ops, |o| {
                let mut b = [0; 24];
                b[..4].copy_from_slice(&[o.opcode, o.op1_type, o.op2_type, o.result_type]);
                b[4..8].copy_from_slice(&o.op1.to_le_bytes());
                b[8..12].copy_from_slice(&o.op2.to_le_bytes());
                b[12..16].copy_from_slice(&o.result.to_le_bytes());
                b[16..20].copy_from_slice(&o.extended_value.to_le_bytes());
                b[20..].copy_from_slice(&o.lineno.to_le_bytes());
                b
            });
            let checks = crate::zend_execute::const_expr_checks(ops);
            w.count(checks.len());
            w.records(&checks, |i| i.to_le_bytes());
            let literals = block.literals();
            w.sized(|w| {
                w.count(literals.len());
                for v in literals {
                    v.encode(w)?;
                    w.u32(u32::from(v.extra()));
                }
                Ok(())
            })?;
            vars.encode(w)?;
            w.u32(*last_var);
            w.u32(*t);
            w.zstr(filename);
            w.zstr(function_name);
            w.u32(*num_args);
            w.u32(*required_num_args);
            // (Not a count of what follows: it has no bound in the input.)
            w.u32(
                u32::try_from(cache.len())
                    .ok()
                    .filter(|&n| n <= MAX_CACHE_SLOTS)
                    .ok_or(EncodeError("run-time cache size"))?,
            );
            w.u32(u32::from(crate::zend_execute::first_kept(kept_from)));
            w.count(try_catch.len());
            for tc in try_catch {
                w.u32(tc.try_op);
                w.u32(tc.catch_op);
                w.u32(tc.finally_op);
                w.u32(tc.finally_end);
            }
            w.count(live_range.len());
            for lr in live_range {
                w.u32(lr.var);
                w.u32(lr.start);
                w.u32(lr.end);
            }
            scope_lc.encode(w)?;
            w.bool(*has_type_hints);
            w.u32(*return_mask);
            static_variables.encode(w)?;
            w.u64(*ref_args);
            w.u32(*fn_flags);
            w.bool(*strict_types);
            w.bool(*returns_ref);
            Ok(())
        })
    }

    fn function(&mut self, f: &Fun) -> EResult {
        let apart = function_can_be_shared(f);
        self.w.bool(apart);
        if apart {
            let (id, new) = self.apart_ids.get(Fun::as_ptr(f));
            self.w.u32(id);
            if new {
                self.apart.push(f.clone());
            }
            return Ok(());
        }
        let (id, new) = self.functions.get(crate::func::Fun::as_ptr(f));
        self.w.u32(id);
        if !new {
            return Ok(());
        }
        self.w.zstr(&f.name);
        self.params(&f.params)?;
        self.w.u32(f.required);
        self.return_type(f.return_type.as_ref());
        self.w.u32(f.flags);
        self.code(&f.code)?;
        self.w.u32(f.line_start);
        self.w.u32(f.line_end);
        f.doc_comment.encode(self.w)?;
        f.uses.encode(self.w)?;
        f.class_name.encode(self.w)?;
        self.attributes(&f.attributes)?;
        f.hook_prop.encode(self.w)
    }

    fn opt_function(&mut self, f: Option<&Fun>) -> EResult {
        match f {
            None => {
                self.w.u8(0);
                Ok(())
            }
            Some(f) => {
                self.w.u8(1);
                self.function(f)
            }
        }
    }

    fn hooks(&mut self, h: &Rc<PropHooks>) -> EResult {
        let (id, new) = self.hooks.get(Rc::as_ptr(h));
        self.w.u32(id);
        if !new {
            return Ok(());
        }
        self.opt_function(h.get.as_ref())?;
        self.opt_function(h.set.as_ref())?;
        self.w.bool(h.final_get);
        self.w.bool(h.final_set);
        self.w.bool(h.abstract_get);
        self.w.bool(h.abstract_set);
        self.w.zstr(&h.class);
        Ok(())
    }

    fn class(&mut self, c: &Rc<ClassDecl>) -> EResult {
        let (id, new) = self.classes.get(Rc::as_ptr(c));
        self.w.u32(id);
        if !new {
            return Ok(());
        }
        self.w.zstr(&c.name);
        c.kind.encode(self.w)?;
        self.w.u32(c.flags);
        c.parent.encode(self.w)?;
        c.interfaces.encode(self.w)?;
        c.traits.encode(self.w)?;
        c.trait_rules.encode(self.w)?;
        self.w.count(c.consts.len());
        for k in &c.consts {
            self.w.zstr(&k.name);
            self.expr(&k.value)?;
            self.w.u32(k.flags);
            k.ty.encode(self.w)?;
            k.doc_comment.encode(self.w)?;
            self.attributes(&k.attributes)?;
            self.w.u32(k.line);
            self.w.u32(k.cases_before);
        }
        self.w.count(c.props.len());
        for p in &c.props {
            self.w.zstr(&p.name);
            self.opt_expr(p.default.as_ref())?;
            self.w.u32(p.flags);
            p.ty.encode(self.w)?;
            p.doc_comment.encode(self.w)?;
            self.attributes(&p.attributes)?;
            self.w.u32(p.line);
            match &p.hooks {
                None => self.w.u8(0),
                Some(h) => {
                    self.w.u8(1);
                    self.hooks(h)?;
                }
            }
        }
        self.w.count(c.methods.len());
        for m in &c.methods {
            self.w.zstr(&m.name);
            self.function(&m.func)?;
            self.w.u32(m.flags);
        }
        self.w.count(c.cases.len());
        for (name, value, line) in &c.cases {
            self.w.zstr(name);
            self.opt_expr(value.as_ref())?;
            self.w.u32(*line);
        }
        self.w.count(c.case_attributes.len());
        for attrs in &c.case_attributes {
            self.attributes(attrs)?;
        }
        c.case_doc_comments.encode(self.w)?;
        c.backing.encode(self.w)?;
        self.attributes(&c.attributes)?;
        c.doc_comment.encode(self.w)?;
        self.w.zstr(&c.filename);
        self.w.u32(c.line_start);
        self.w.u32(c.line_end);
        Ok(())
    }

    /// Writes the bodies of the referenced tables until none is left;
    /// a body may reference further tables. A `0` ends the list.
    fn tables(&mut self) -> EResult {
        while let Some((id, table)) = self.pending.pop() {
            self.w.u8(1);
            self.w.u32(id);
            let functions = table.functions.to_vec();
            self.w.count(functions.len());
            for f in &functions {
                self.function(f)?;
            }
            let classes = table.classes.to_vec();
            self.w.count(classes.len());
            for c in &classes {
                self.class(c)?;
            }
            let attrs = table.const_attributes.to_vec();
            self.w.count(attrs.len());
            for a in &attrs {
                self.attr_list(a)?;
            }
        }
        self.w.u8(0);
        Ok(())
    }

    fn unit(&mut self, unit: &CompiledUnit) -> EResult {
        self.function(&unit.main)?;
        unit.hoisted_functions.encode(self.w)?;
        unit.hoisted_classes.encode(self.w)?;
        self.table(&unit.decls);
        unit.warnings.encode(self.w)?;
        self.w.u32(unit.anon_end);
        self.w.u32(unit.meta.anon_base);
        unit.meta.halt_offset.encode(self.w)?;
        unit.meta.auto_globals.encode(self.w)?;
        self.w.bool(unit.meta.delayed_binding);
        self.tables()
    }
}

/// Appends `unit` to `w`; where its op arrays are.
///
/// # Errors
/// When the unit holds a value without a compile-time form; such a unit
/// is not cached.
pub fn encode_unit(unit: &CompiledUnit, w: &mut Writer) -> EResult<Bodies> {
    let mut e = Encoder::new(w);
    e.unit(unit)?;
    e.lists()?;
    Ok(e.bodies)
}

/// Appends a preload image to `w`.
///
/// # Errors
/// When a declaration holds a value without a compile-time form.
pub(crate) fn encode_declarations(d: &PersistentDeclarations, w: &mut Writer) -> EResult {
    let mut e = Encoder::new(w);
    e.declarations(d)?;
    e.lists()
}

/// Objects decoded so far, by id; `None` while an object's body is
/// being read (a reference to it then would be a cycle).
struct Slots<T>(Vec<Option<T>>);

impl<T> Default for Slots<T> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<T: Clone> Slots<T> {
    /// The object `id` refers to, or `None` when `id` is the next new
    /// one (its slot is then reserved and its body follows).
    fn lookup(&mut self, id: u32) -> DResult<Option<T>> {
        let idx = id as usize;
        match idx.cmp(&self.0.len()) {
            std::cmp::Ordering::Less => self.0[idx]
                .clone()
                .map(Some)
                .ok_or(DecodeError("reference cycle")),
            std::cmp::Ordering::Equal => {
                self.0.push(None);
                Ok(None)
            }
            std::cmp::Ordering::Greater => Err(DecodeError("object id out of order")),
        }
    }

    fn fill(&mut self, id: u32, obj: T) -> T {
        self.0[id as usize] = Some(obj.clone());
        obj
    }
}

/// Reads a compiled unit.
struct Decoder<'r, 'a> {
    r: &'r mut Reader<'a>,
    functions: Slots<Fun>,
    code: Slots<crate::func::Handle<Code>>,
    classes: Slots<Rc<ClassDecl>>,
    hooks: Slots<Rc<PropHooks>>,
    attr_lists: Slots<Rc<Vec<AttributeInfo>>>,
    param_lists: Slots<Rc<Few<ParamInfo>>>,
    lists: Lists,
    /// What a unit with functions of the image's holds.
    lease: Option<Rc<Lease>>,
    /// Where the functions and lists begin, which is where the rest ends.
    end: usize,
    /// Tables are created empty at first reference and filled later.
    tables: Vec<crate::func::Handle<DeclTable>>,
    filled: Vec<bool>,
    /// The table of every code that declares nothing.
    nothing: crate::func::Handle<DeclTable>,
    /// C's op arrays whose static variables are their function's, by the
    /// address of the code that holds them: each attached when the
    /// function whose code it is has been read (`static_variables_ptr`).
    zend_pending: rustc_hash::FxHashMap<usize, Body>,
    /// The image, when op arrays can be left in it until they are needed.
    image: Option<Rc<SharedImage>>,
}

impl<'r, 'a> Decoder<'r, 'a> {
    fn new(r: &'r mut Reader<'a>, image: Option<Rc<SharedImage>>) -> Self {
        Decoder {
            r,
            functions: Slots::default(),
            code: Slots::default(),
            classes: Slots::default(),
            hooks: Slots::default(),
            attr_lists: Slots::default(),
            param_lists: Slots::default(),
            lists: Lists::default(),
            lease: None,
            end: 0,
            tables: Vec::new(),
            filled: Vec::new(),
            nothing: crate::func::Handle::new(DeclTable::default()),
            zend_pending: rustc_hash::FxHashMap::default(),
            image,
        }
    }

    /// Fails when a C op array that belongs to a function was read but no
    /// function holds its code.
    fn zend_all_attached(&self) -> DResult<()> {
        if self.zend_pending.is_empty() {
            Ok(())
        } else {
            Err(DecodeError("C op array without its function"))
        }
    }

    /// Reads what [`Encoder::declarations`] wrote. The sources the
    /// preload parsed are not part of the image (reflection parses a
    /// file again when it needs one).
    fn declarations(&mut self) -> DResult<PersistentDeclarations> {
        let n = self.r.count()?;
        let mut functions = prealloc(n);
        for _ in 0..n {
            let name = self.r.zstr()?;
            functions.push((name, self.function()?));
        }
        let n = self.r.count()?;
        let mut classes = prealloc(n);
        for _ in 0..n {
            classes.push(self.class()?);
        }
        let install_order = Vec::decode(self.r)?;
        let aliases = Vec::decode(self.r)?;
        let n = self.r.count()?;
        let mut units = prealloc(n);
        for _ in 0..n {
            units.push(Rc::new(self.unit()?));
        }
        let n = self.r.count()?;
        let mut halt_offsets = HashMap::new();
        for _ in 0..n {
            let file = self.r.zstr()?;
            halt_offsets.insert(file, self.r.i64()?);
        }
        let info = PreloadInfo {
            functions: Vec::decode(self.r)?,
            classes: Vec::decode(self.r)?,
            scripts: Vec::decode(self.r)?,
        };
        self.tables()?;
        self.zend_all_attached()?;
        Ok(PersistentDeclarations {
            functions,
            classes,
            install_order,
            aliases,
            units,
            halt_offsets,
            parsed_sources: HashMap::new(),
            info: Rc::new(info),
        })
    }

    fn table(&mut self) -> DResult<crate::func::Handle<DeclTable>> {
        let id = self.r.u32()?;
        if id == NO_DECLARATIONS {
            return Ok(self.nothing.clone());
        }
        let idx = id as usize;
        match idx.cmp(&self.tables.len()) {
            std::cmp::Ordering::Less => Ok(self.tables[idx].clone()),
            std::cmp::Ordering::Equal => {
                let t = crate::func::Handle::new(DeclTable::default());
                self.tables.push(t.clone());
                self.filled.push(false);
                Ok(t)
            }
            std::cmp::Ordering::Greater => Err(DecodeError("table id out of order")),
        }
    }

    fn expr(&mut self) -> DResult<ConstExpr> {
        match self.r.u8()? {
            0 => Ok(ConstExpr::Value(crate::zend_opcode::persist_const_value(
                php_runtime::Value::decode(self.r)?,
            ))),
            1 => Ok(ConstExpr::Code(self.code()?)),
            _ => Err(DecodeError("invalid const expr tag")),
        }
    }

    fn opt_expr(&mut self) -> DResult<Option<ConstExpr>> {
        match self.r.u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.expr()?)),
            _ => Err(DecodeError("invalid option tag")),
        }
    }

    fn attributes(&mut self) -> DResult<Vec<AttributeInfo>> {
        let n = self.r.count()?;
        let mut out = prealloc(n);
        for _ in 0..n {
            let name = self.r.zstr()?;
            let arg_count = self.r.count()?;
            let mut args = prealloc(arg_count);
            for _ in 0..arg_count {
                let arg_name = Option::decode(self.r)?;
                args.push((arg_name, self.expr()?));
            }
            out.push(AttributeInfo {
                name,
                args,
                line: self.r.u32()?,
                strict: self.r.bool()?,
                source: match self.r.u8()? {
                    0 => None,
                    1 => Some(Rc::new(AttributeSource {
                        namespace: self.r.zstr()?,
                        args: Vec::decode(self.r)?,
                    })),
                    _ => return Err(DecodeError("invalid option tag")),
                },
                class_cache: crate::class::AttrClassCache::default(),
            });
        }
        Ok(out)
    }

    fn attr_list(&mut self) -> DResult<Rc<Vec<AttributeInfo>>> {
        let id = self.r.u32()?;
        if let Some(a) = self.attr_lists.lookup(id)? {
            return Ok(a);
        }
        let attrs = Rc::new(self.attributes()?);
        Ok(self.attr_lists.fill(id, attrs))
    }

    /// Reads the lists the functions name by their numbers, or finds them
    /// where another process put them.
    fn lists(&mut self) -> DResult<()> {
        const WHERE: DecodeError = DecodeError("where the lists are");
        let start = self.r.position();
        let end = self.r.len().checked_sub(8).ok_or(WHERE)?;
        self.r.go_to(end)?;
        self.end = self.r.u32()? as usize;
        let lists = self.r.u32()? as usize;
        if let Some(lists) = self.image.as_ref().and_then(|i| i.lists()) {
            self.lists = lists;
        } else {
            self.r.go_to(lists)?;
            let n = self.r.count()?;
            let mut params = prealloc(n);
            for _ in 0..n {
                params.push(self.param_list()?);
            }
            self.lists.params = params.into();
            self.lists.returns = Few::decode(self.r)?;
            if self.r.position() != end {
                return Err(WHERE);
            }
            self.r.go_to(self.end)?;
            self.lists.functions = self.functions_apart()?;
            if self.r.position() != lists {
                return Err(WHERE);
            }
            if let Some(lists) = (self.image.as_ref()).and_then(|i| i.share_lists(&self.lists)) {
                self.lists = lists;
            }
        }
        if self.lists.functions.first().is_some_and(|f| f.is_for_all()) {
            self.lease = self.image.as_ref().map(super::for_all::lease);
        }
        self.r.go_to(start)
    }

    /// What [`Encoder::function_apart`] wrote. They are read before the lists
    /// of functions they declare are filled: these name later ones.
    fn functions_apart(&mut self) -> DResult<Few<Fun>> {
        let mut functions = Vec::new();
        let mut declared = Vec::new();
        loop {
            match self.r.u8()? {
                0 => break,
                1 => functions.push(self.function_apart(&mut declared)?),
                _ => return Err(DecodeError("invalid function marker")),
            }
        }
        for (table, numbers) in declared {
            let list = numbers
                .into_iter()
                .map(|n: u32| functions.get(n as usize).cloned());
            let list: Option<Vec<Fun>> = list.collect();
            table.functions.fill(list.ok_or(NO_LIST)?);
        }
        Ok(functions.into())
    }

    fn function_apart(
        &mut self,
        declared: &mut Vec<(Handle<DeclTable>, Vec<u32>)>,
    ) -> DResult<Fun> {
        let name = self.r.zstr()?;
        let params = self.params()?;
        let return_type = self.return_type()?;
        let required = self.r.u32()?;
        let flags = self.r.u32()?;
        let line_start = self.r.u32()?;
        let line_end = self.r.u32()?;
        let doc_comment = Option::decode(self.r)?;
        let uses = Vec::<ClosureUse>::decode(self.r)?.into();
        let class_name = Option::decode(self.r)?;
        let hook_prop = Option::decode(self.r)?;
        let mut data = OpArray {
            cv_names: Few::decode(self.r)?,
            num_statics: self.r.u32()?,
            static_vars: Few::decode(self.r)?,
            filename: self.r.zstr()?,
            strict_types: self.r.bool()?,
            decls: self.nothing.clone(),
            cv_index: std::cell::OnceCell::new(),
        };
        let n = self.r.count()?;
        if n != 0 {
            let mut numbers = prealloc(n);
            for _ in 0..n {
                if !self.r.bool()? {
                    return Err(NO_LIST);
                }
                numbers.push(self.r.u32()?);
            }
            data.decls = Handle::new(DeclTable::default());
            declared.push((data.decls.clone(), numbers));
        }
        let mut statics = false;
        let body = match self.r.u8()? {
            0 => None,
            1 => {
                let shared = Shared {
                    decls: self.r.bool()?.then(|| data.decls.clone()),
                    arg_info: params.clone(),
                    return_type: return_type.clone(),
                };
                statics = self.r.bool()?;
                Some(self.zend_body(shared)?)
            }
            _ => return Err(DecodeError("invalid option tag")),
        };
        let f = Fun::new(UserFunction {
            code: Code::with_ops(data, crate::bytecode_cache::body::OpArraySlot::default()),
            uses,
            flags,
            call_shape: crate::func::CallShape::default(),
            required,
            line_start,
            name,
            params,
            return_type,
            doc_comment,
            own_statics: crate::func::Statics::default(),
            class_name,
            attributes: Few::new(),
            hook_prop,
            line_end,
            held_by: std::cell::Cell::default(),
        });
        if let Some(mut oa) = body {
            if statics {
                oa.belongs_to(Fun::as_ptr(&f));
            }
            f.code.zend.fill(oa.into_slot());
        }
        Ok(f)
    }

    /// Fails unless all was read up to the lists.
    fn all_read(&mut self) -> DResult<()> {
        if self.r.position() != self.end {
            return Err(DecodeError("trailing bytes"));
        }
        self.r.go_to(self.r.len())
    }

    fn return_type(&mut self) -> DResult<Option<One<TypeDecl>>> {
        let id = self.r.u32()?;
        if id == NO_TYPE {
            return Ok(None);
        }
        let ty = self.lists.returns.get(id as usize);
        ty.cloned().map(Some).ok_or(NO_LIST)
    }

    fn params(&mut self) -> DResult<Few<ParamInfo>> {
        let plain = self.r.bool()?;
        let id = self.r.u32()?;
        if plain {
            return self.lists.params.get(id as usize).cloned().ok_or(NO_LIST);
        }
        if let Some(p) = self.param_lists.lookup(id)? {
            return Ok((*p).clone());
        }
        let list = Rc::new(self.param_list()?);
        Ok((*self.param_lists.fill(id, list)).clone())
    }

    fn param_list(&mut self) -> DResult<Few<ParamInfo>> {
        let n = self.r.count()?;
        let mut out = prealloc(n);
        for _ in 0..n {
            out.push(ParamInfo {
                name: self.r.zstr()?,
                by_ref: self.r.bool()?,
                variadic: self.r.bool()?,
                ty: Option::decode(self.r)?,
                has_default: self.r.bool()?,
                default_text: Option::decode(self.r)?,
                promote: self.r.u32()?,
                sensitive: self.r.bool()?,
                default_expr: self.opt_expr()?.map(One::new),
                doc_comment: Option::decode(self.r)?,
                attributes: self.attributes()?.into(),
            });
        }
        Ok(out.into())
    }

    fn code(&mut self) -> DResult<crate::func::Handle<Code>> {
        let id = self.r.u32()?;
        if let Some(c) = self.code.lookup(id)? {
            return Ok(c);
        }
        let code = OpArray {
            cv_names: Few::decode(self.r)?,
            num_statics: self.r.u32()?,
            static_vars: Few::decode(self.r)?,
            filename: self.r.zstr()?,
            strict_types: self.r.bool()?,
            decls: self.table()?,
            cv_index: std::cell::OnceCell::new(),
        };
        let zend = match self.r.u8()? {
            0 => None,
            1 => Some(self.zend_op_array()?),
            _ => return Err(DecodeError("invalid option tag")),
        };
        // Its function's static variables: attached with the function.
        let (own, pending) = match zend {
            Some((oa, true)) => (None, Some(oa)),
            Some((oa, false)) => (Some(oa), None),
            None => (None, None),
        };
        let code = Code::with_ops(code, own.map(Body::into_slot).unwrap_or_default());
        let code = self.code.fill(id, code);
        if let Some(oa) = pending {
            self.zend_pending
                .insert(crate::func::Handle::as_ptr(&code) as usize, oa);
        }
        Ok(code)
    }

    /// Reads what [`Encoder::zend_op_array`] wrote, or with an image that
    /// can be read later, only what the op array shares with its unit. With
    /// it, whether its static variables are its function's (set when that
    /// function has been read).
    fn zend_op_array(&mut self) -> DResult<(Body, bool)> {
        let decls = match self.r.u8()? {
            0 => None,
            1 => Some(self.table()?),
            _ => return Err(DecodeError("invalid option tag")),
        };
        let shared = Shared {
            decls,
            arg_info: self.params()?,
            return_type: self.return_type()?,
        };
        let statics = self.r.bool()?;
        Ok((self.zend_body(shared)?, statics))
    }

    /// Reads what [`Encoder::zend_body`] wrote, or leaves it.
    fn zend_body(&mut self, shared: Shared) -> DResult<Body> {
        let len = self.r.sized()?;
        let at = self.r.position();
        let small = |n: usize| u32::try_from(n).map_err(|_| DecodeError("length overflow"));
        let body = if let Some(image) = &self.image {
            self.r.skip(len)?;
            Body::Stored(Stored {
                image: image.clone(),
                at: small(at)?,
                len: small(len)?,
                shared,
                statics_of: std::ptr::null(),
            })
        } else {
            let oa = decode_op_array(self.r, shared, None)?;
            if self.r.position() != at + len {
                return Err(DecodeError("length of a C op array"));
            }
            Body::Made(oa)
        };
        Ok(body)
    }

    fn function(&mut self) -> DResult<Fun> {
        let apart = self.r.bool()?;
        let id = self.r.u32()?;
        if apart {
            return self
                .lists
                .functions
                .get(id as usize)
                .cloned()
                .ok_or(NO_LIST);
        }
        if let Some(f) = self.functions.lookup(id)? {
            return Ok(f);
        }
        let f = Fun::new(UserFunction {
            name: self.r.zstr()?,
            params: self.params()?,
            required: self.r.u32()?,
            return_type: self.return_type()?,
            flags: self.r.u32()?,
            code: self.code()?,
            line_start: self.r.u32()?,
            line_end: self.r.u32()?,
            held_by: std::cell::Cell::default(),
            doc_comment: Option::decode(self.r)?,
            own_statics: crate::func::Statics::default(),
            uses: Vec::<ClosureUse>::decode(self.r)?.into(),
            class_name: Option::decode(self.r)?,
            attributes: self.attributes()?.into(),
            hook_prop: Option::decode(self.r)?,
            call_shape: crate::func::CallShape::default(),
        });
        // Its code's op array on C's ops, its static variables this
        // function's.
        if let Some(mut oa) = self
            .zend_pending
            .remove(&(crate::func::Handle::as_ptr(&f.code) as usize))
        {
            oa.belongs_to(crate::func::Fun::as_ptr(&f));
            f.code.zend.fill(oa.into_slot());
        }
        Ok(self.functions.fill(id, f))
    }

    fn opt_function(&mut self) -> DResult<Option<Fun>> {
        match self.r.u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.function()?)),
            _ => Err(DecodeError("invalid option tag")),
        }
    }

    fn hooks(&mut self) -> DResult<Rc<PropHooks>> {
        let id = self.r.u32()?;
        if let Some(h) = self.hooks.lookup(id)? {
            return Ok(h);
        }
        let h = Rc::new(PropHooks {
            get: self.opt_function()?,
            set: self.opt_function()?,
            final_get: self.r.bool()?,
            final_set: self.r.bool()?,
            abstract_get: self.r.bool()?,
            abstract_set: self.r.bool()?,
            class: self.r.zstr()?,
        });
        Ok(self.hooks.fill(id, h))
    }

    fn class(&mut self) -> DResult<Rc<ClassDecl>> {
        let id = self.r.u32()?;
        if let Some(c) = self.classes.lookup(id)? {
            return Ok(c);
        }
        let name = self.r.zstr()?;
        let kind = ClassKind::decode(self.r)?;
        let flags = self.r.u32()?;
        let parent = Option::decode(self.r)?;
        let interfaces = Vec::decode(self.r)?;
        let traits = Vec::decode(self.r)?;
        let trait_rules = Vec::decode(self.r)?;
        let n = self.r.count()?;
        let mut consts = prealloc(n);
        for _ in 0..n {
            consts.push(ConstDecl {
                name: self.r.zstr()?,
                value: self.expr()?,
                flags: self.r.u32()?,
                ty: Option::decode(self.r)?,
                doc_comment: Option::decode(self.r)?,
                attributes: self.attributes()?,
                line: self.r.u32()?,
                cases_before: self.r.u32()?,
            });
        }
        let n = self.r.count()?;
        let mut props = prealloc(n);
        for _ in 0..n {
            props.push(PropDecl {
                name: self.r.zstr()?,
                default: self.opt_expr()?,
                flags: self.r.u32()?,
                ty: Option::decode(self.r)?,
                doc_comment: Option::decode(self.r)?,
                attributes: self.attributes()?,
                line: self.r.u32()?,
                hooks: match self.r.u8()? {
                    0 => None,
                    1 => Some(self.hooks()?),
                    _ => return Err(DecodeError("invalid option tag")),
                },
            });
        }
        let n = self.r.count()?;
        let mut methods = prealloc(n);
        for _ in 0..n {
            let name = self.r.zstr()?;
            methods.push(MethodDecl {
                // (Interned as `zend_begin_method_decl()` has it.)
                lc_name: ZStr::intern_permanent(name.to_ascii_lowercase()),
                name,
                func: self.function()?,
                flags: self.r.u32()?,
            });
        }
        let n = self.r.count()?;
        let mut cases = prealloc(n);
        for _ in 0..n {
            cases.push((self.r.zstr()?, self.opt_expr()?, self.r.u32()?));
        }
        let n = self.r.count()?;
        let mut case_attributes = prealloc(n);
        for _ in 0..n {
            case_attributes.push(self.attributes()?);
        }
        let c = Rc::new(ClassDecl {
            lc_name: name.to_ascii_lowercase(),
            name,
            kind,
            flags,
            parent,
            interfaces,
            traits,
            trait_rules,
            consts,
            props,
            methods,
            cases,
            case_attributes,
            case_doc_comments: Vec::decode(self.r)?,
            backing: Option::decode(self.r)?,
            attributes: self.attributes()?,
            doc_comment: Option::decode(self.r)?,
            filename: self.r.zstr()?,
            line_start: self.r.u32()?,
            line_end: self.r.u32()?,
            kept: crate::classlink::KeptSlot::default(),
        });
        Ok(self.classes.fill(id, c))
    }

    fn tables(&mut self) -> DResult<()> {
        loop {
            match self.r.u8()? {
                0 => break,
                1 => {}
                _ => return Err(DecodeError("invalid table marker")),
            }
            let idx = self.r.u32()? as usize;
            if self.filled.get(idx).copied() != Some(false) {
                return Err(DecodeError("table body for unknown or filled table"));
            }
            self.filled[idx] = true;
            let table = self.tables[idx].clone();
            let n = self.r.count()?;
            let mut functions = prealloc(n);
            for _ in 0..n {
                functions.push(self.function()?);
            }
            let n = self.r.count()?;
            let mut classes = prealloc(n);
            for _ in 0..n {
                classes.push(self.class()?);
            }
            let n = self.r.count()?;
            let mut attrs = prealloc(n);
            for _ in 0..n {
                attrs.push(self.attr_list()?);
            }
            table.functions.fill(functions);
            table.classes.fill(classes);
            table.const_attributes.fill(attrs);
        }
        if self.filled.iter().all(|&f| f) {
            Ok(())
        } else {
            Err(DecodeError("declaration table without body"))
        }
    }

    fn unit(&mut self) -> DResult<CompiledUnit> {
        let main = self.function()?;
        let unit = CompiledUnit {
            main,
            hoisted_functions: Vec::decode(self.r)?,
            hoisted_classes: Vec::decode(self.r)?,
            decls: self.table()?,
            warnings: Vec::decode(self.r)?,
            anon_end: self.r.u32()?,
            meta: crate::compiler::UnitMeta {
                anon_base: self.r.u32()?,
                halt_offset: Option::decode(self.r)?,
                auto_globals: Vec::decode(self.r)?,
                delayed_binding: self.r.bool()?,
            },
            // Read back from the script cache.
            in_script_cache: Cell::new(true),
            brief: std::cell::OnceCell::new(),
            // (Compiled for the script cache: nothing substituted from the
            // class table.)
            ct_asked: Vec::new(),
            lease: self.lease.clone(),
        };
        self.tables()?;
        self.zend_all_attached()?;
        Ok(unit)
    }
}

/// The block of `ops` and `literals`, ready to run: the ops have their
/// handlers, those numbered in `checks` a constant expression's.
fn new_block(ops: &[ZendOp], literals: Vec<Value>, checks: &[u32]) -> DResult<OpBlock> {
    let block = {
        let _persist = crate::zend_opcode::PersistImmutableLiterals::new(true);
        OpBlock::from_parts(ops, literals)
    };
    // SAFETY: the block's ops, written only through this view, before
    // anything runs them.
    let ops = unsafe {
        std::slice::from_raw_parts_mut(block.ops().as_ptr().cast_mut(), block.ops().len())
    };
    if !crate::zend_execute::set_handlers(ops) {
        return Err(DecodeError("C op without a handler"));
    }
    if !crate::zend_execute::set_const_expr_checks(ops, checks) {
        return Err(DecodeError("constant expression's op out of its op array"));
    }
    Ok(block)
}

/// Reads the part of an op array [`Encoder::zend_op_array`] wrote for
/// itself, `shared` being the rest: the ops laid out as
/// `pass_two` lays them out, each given its handler again
/// (`zend_file_cache_unserialize_op_array`), every literal string
/// interned as the compiler interns it (`zend_insert_literal`), the
/// run-time cache empty.
#[allow(clippy::too_many_lines)] // every field, in the order written
///
/// `block`: its ops and literals, if they were read before.
pub(super) fn decode_op_array(
    r: &mut Reader<'_>,
    shared: Shared,
    block: Option<OpBlock>,
) -> DResult<Box<ZendOpArray>> {
    let Shared {
        decls,
        arg_info,
        return_type,
    } = shared;
    let ty = r.u8()?;
    let mut n = r.count()?;
    if block.is_some() {
        r.skip(n.saturating_mul(24))?;
        n = 0;
    }
    let mut ops: Vec<ZendOp> = prealloc(n);
    for _ in 0..n {
        let opcode = r.u8()?;
        let op1_type = r.u8()?;
        let op2_type = r.u8()?;
        let result_type = r.u8()?;
        let op1 = r.u32()?;
        let op2 = r.u32()?;
        let result = r.u32()?;
        let extended_value = r.u32()?;
        let lineno = r.u32()?;
        ops.push(ZendOp {
            handler: 0,
            op1,
            op2,
            result,
            extended_value,
            lineno,
            opcode,
            op1_type,
            op2_type,
            result_type,
        });
    }
    let n = r.count()?;
    let mut checks = prealloc(n);
    for _ in 0..n {
        checks.push(r.u32()?);
    }
    let len = r.sized()?;
    let n = if block.is_some() {
        r.skip(len)?;
        0
    } else {
        r.count()?
    };
    let mut literals: Vec<Value> = prealloc(n);
    for _ in 0..n {
        let v = Value::decode(r)?;
        let extra = u16::try_from(r.u32()?).map_err(|_| DecodeError("literal extra"))?;
        let mut v = match v.into_owned() {
            Owned::Str(s) => Value::Str(s.into_interned()),
            Owned::Array(mut a) => {
                crate::compiler::intern_array_strings(&mut a);
                Value::Array(a)
            }
            other => Value::from(other),
        };
        v.set_extra(extra);
        literals.push(v);
    }
    let mut vars: Vec<php_runtime::ZStr> = Vec::decode(r)?;
    for v in &mut vars {
        *v = std::mem::take(v).into_interned();
    }
    let last_var = r.u32()?;
    let t = r.u32()?;
    let filename = r.zstr()?;
    let function_name = r.zstr()?;
    let num_args = r.u32()?;
    let required_num_args = r.u32()?;
    let cache_len = r.u32()?;
    if cache_len > MAX_CACHE_SLOTS {
        return Err(DecodeError("run-time cache size"));
    }
    let cache_len = cache_len as usize;
    let kept_from = u16::try_from(r.u32()?).map_err(|_| DecodeError("kept cache slots"))?;
    let n = r.count()?;
    let mut try_catch = prealloc(n);
    for _ in 0..n {
        try_catch.push(TryCatch {
            try_op: r.u32()?,
            catch_op: r.u32()?,
            finally_op: r.u32()?,
            finally_end: r.u32()?,
        });
    }
    let n = r.count()?;
    let mut live_range = prealloc(n);
    for _ in 0..n {
        live_range.push(LiveRange {
            var: r.u32()?,
            start: r.u32()?,
            end: r.u32()?,
        });
    }
    let scope_lc = Option::decode(r)?;
    let has_type_hints = r.bool()?;
    let return_mask = r.u32()?;
    let static_variables = Few::decode(r)?;
    let ref_args = r.u64()?;
    let fn_flags = r.u32()?;
    let strict_types = r.bool()?;
    let returns_ref = r.bool()?;
    if ty != crate::zend_execute::ZEND_USER_FUNCTION
        || vars.len() != last_var as usize
        || (block.is_none()
            && !zend_ops_in_range(&ops, &literals, last_var, t, &try_catch, &live_range))
    {
        return Err(DecodeError(
            "C op operand, jump or range out of its op array",
        ));
    }
    let block = match block {
        Some(block) => block,
        None => new_block(&ops, literals, &checks)?,
    };
    let oa = ZendOpArray {
        ty,
        block,
        vars: vars.into(),
        last_var,
        t,
        filename,
        function_name,
        num_args,
        required_num_args,
        cache: crate::run_time_cache::RunTimeCache::new(cache_len),
        cache_epoch: Cell::new(0),
        kept_from: Cell::new(kept_from),
        try_catch: try_catch.into(),
        live_range: live_range.into(),
        decls,
        scope_lc,
        arg_info,
        has_type_hints,
        return_type,
        scope_ptr: Cell::new(0),
        closure_data: std::ptr::null(),
        closure_obj: 0,
        lambdas: Cell::new(std::ptr::null()),
        return_mask,
        static_variables,
        ref_args,
        statics_of: std::ptr::null(),
        fn_flags,
        strict_types,
        returns_ref,
        code_scope: Cell::new(crate::zend_execute::CODE_SCOPE_OPEN),
    };
    Ok(Box::new(oa))
}

/// What `read` makes of `r` after the lists it names.
fn whole<'r, 'a, T>(
    r: &'r mut Reader<'a>,
    image: Option<Rc<SharedImage>>,
    read: impl FnOnce(&mut Decoder<'r, 'a>) -> DResult<T>,
) -> DResult<T> {
    let mut d = Decoder::new(r, image);
    d.lists()?;
    let made = read(&mut d)?;
    d.all_read()?;
    Ok(made)
}

/// Reads a unit written by [`encode_unit`].
///
/// # Errors
/// When the input is truncated or malformed.
pub fn decode_unit(r: &mut Reader<'_>) -> DResult<CompiledUnit> {
    whole(r, None, Decoder::unit)
}

/// [`decode_unit`] of `image`, in which the op arrays are left.
///
/// # Errors
/// When the rest is truncated or malformed.
pub(super) fn decode_unit_in_place(
    r: &mut Reader<'_>,
    image: Rc<SharedImage>,
) -> DResult<CompiledUnit> {
    whole(r, Some(image), Decoder::unit)
}

/// Reads a preload image written by [`encode_declarations`].
///
/// # Errors
/// When the input is truncated or malformed.
pub(crate) fn decode_declarations(r: &mut Reader<'_>) -> DResult<PersistentDeclarations> {
    whole(r, None, Decoder::declarations)
}

impl Codec for ClassKind {
    fn encode(&self, w: &mut Writer) -> EResult {
        w.u8(match self {
            ClassKind::Class => 0,
            ClassKind::Interface => 1,
            ClassKind::Trait => 2,
            ClassKind::Enum => 3,
        });
        Ok(())
    }
    fn decode(r: &mut Reader<'_>) -> DResult<Self> {
        Ok(match r.u8()? {
            0 => ClassKind::Class,
            1 => ClassKind::Interface,
            2 => ClassKind::Trait,
            3 => ClassKind::Enum,
            _ => return Err(DecodeError("invalid class kind")),
        })
    }
}

impl Codec for TraitRule {
    fn encode(&self, w: &mut Writer) -> EResult {
        match self {
            TraitRule::Precedence {
                trait_name,
                method,
                insteadof,
            } => {
                w.u8(0);
                w.zstr(trait_name);
                w.zstr(method);
                insteadof.encode(w)
            }
            TraitRule::Alias {
                trait_name,
                method,
                flags,
                alias,
            } => {
                w.u8(1);
                trait_name.encode(w)?;
                w.zstr(method);
                w.u32(*flags);
                alias.encode(w)
            }
        }
    }
    fn decode(r: &mut Reader<'_>) -> DResult<Self> {
        Ok(match r.u8()? {
            0 => TraitRule::Precedence {
                trait_name: r.zstr()?,
                method: r.zstr()?,
                insteadof: Vec::decode(r)?,
            },
            1 => TraitRule::Alias {
                trait_name: Option::decode(r)?,
                method: r.zstr()?,
                flags: r.u32()?,
                alias: Option::decode(r)?,
            },
            _ => return Err(DecodeError("invalid trait rule")),
        })
    }
}

impl Codec for TypeMember {
    fn encode(&self, w: &mut Writer) -> EResult {
        match self {
            TypeMember::Class(i) => {
                w.u8(0);
                w.count(*i);
            }
            TypeMember::Intersection(i) => {
                w.u8(1);
                w.count(*i);
            }
            TypeMember::Iterable => w.u8(2),
        }
        Ok(())
    }
    fn decode(r: &mut Reader<'_>) -> DResult<Self> {
        Ok(match r.u8()? {
            0 => TypeMember::Class(usize::decode(r)?),
            1 => TypeMember::Intersection(usize::decode(r)?),
            2 => TypeMember::Iterable,
            _ => return Err(DecodeError("invalid type member")),
        })
    }
}

/// `members`, or for those of a type naming one class, as most do that name
/// any, the one list all such types have.
fn one_list(members: Few<TypeMember>) -> Few<TypeMember> {
    thread_local! {
        static ONE_CLASS: Few<TypeMember> = vec![TypeMember::Class(0)].into();
    }
    if members == [TypeMember::Class(0)] {
        return ONE_CLASS.with(Few::clone);
    }
    members
}

impl Codec for One<TypeDecl> {
    fn encode(&self, w: &mut Writer) -> EResult {
        (**self).encode(w)
    }
    fn decode(r: &mut Reader<'_>) -> DResult<Self> {
        TypeDecl::decode(r).map(One::new)
    }
}

impl Codec for TypeDecl {
    fn encode(&self, w: &mut Writer) -> EResult {
        w.u32(self.mask);
        self.classes.encode(w)?;
        self.intersections.encode(w)?;
        self.members.encode(w)
    }
    fn decode(r: &mut Reader<'_>) -> DResult<Self> {
        Ok(TypeDecl {
            mask: r.u32()?,
            classes: Few::decode(r)?,
            intersections: Few::decode(r)?,
            members: one_list(Few::decode(r)?),
            lc_cache: std::cell::OnceCell::new(),
            taken: crate::taken::Number::default(),
        })
    }
}

impl Codec for ClosureUse {
    fn encode(&self, w: &mut Writer) -> EResult {
        w.zstr(&self.name);
        w.bool(self.by_ref);
        w.u32(self.parent_cv);
        w.u32(self.cv);
        w.bool(self.implicit);
        Ok(())
    }
    fn decode(r: &mut Reader<'_>) -> DResult<Self> {
        Ok(ClosureUse {
            name: r.zstr()?,
            by_ref: r.bool()?,
            parent_cv: r.u32()?,
            cv: r.u32()?,
            implicit: r.bool()?,
        })
    }
}

/// [`references_in_range`] for an op array on C's ops, its operands as
/// `pass_two` made them: every constant operand the byte offset of one of
/// its literals from its op, every compiled variable and temporary one of
/// its frame's slots, every jump (and jump table entry) the byte offset of
/// one of its ops, every frameless call one of the frameless functions,
/// every `try`/`catch` and live range within its ops and temporaries.
#[allow(
    clippy::cast_possible_wrap,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]
pub(super) fn zend_ops_in_range(
    ops: &[ZendOp],
    literals: &[Value],
    last_var: u32,
    t: u32,
    try_catch: &[TryCatch],
    live_range: &[LiveRange],
) -> bool {
    use crate::zend_op::{op, IS_CONST, IS_CV, IS_TMP_VAR, IS_VAR};
    const OP: u64 = size_of::<ZendOp>() as u64;
    const SLOT: u64 = size_of::<Value>() as u64;
    // (For the remainders below to be masks. An op with a handler of 4 bytes
    // has 28: right as well, by a multiplication.)
    const { assert!(usize::BITS < 64 || (OP.is_power_of_two() && SLOT.is_power_of_two())) };
    let last = ops.len() as i64;
    // (Every op of every script a process compiles comes by here: offsets are
    // compared in bytes and without a sign, one below 0 being past any end.)
    let ops_len = ops.len() as u64 * OP;
    let literals_len = literals.len() as u64 * SLOT;
    // `pass_two`'s block: the literals 16-byte aligned after the ops.
    let lit_base = ops_len.next_multiple_of(16);
    let first_slot = u64::from(crate::zend_op::ex_num_to_var(0));
    let vars_len = u64::from(last_var) * SLOT;
    let slots_len = vars_len + u64::from(t) * SLOT;
    // A frame offset: a compiled variable's (`cv`), or any slot's.
    let slot_ok = |var: u32, cv: bool| {
        let off = u64::from(var).wrapping_sub(first_slot);
        off % SLOT == 0 && off < if cv { vars_len } else { slots_len }
    };
    let from = |at: u64, off: u32| at.wrapping_add_signed(i64::from(off as i32));
    // The literal at byte offset `off` from the op at `at`.
    let literal_at = |at: u64, off: u32| -> Option<u64> {
        let p = from(at, off).wrapping_sub(lit_base);
        (p % SLOT == 0 && p < literals_len).then_some(p / SLOT)
    };
    let literal = |at: u64, off: u32| -> Option<&Value> {
        literals.get(usize::try_from(literal_at(at, off)?).ok()?)
    };
    // The op at byte offset `off` from the op at `at`.
    let jump_ok = |at: u64, off: u32| {
        let p = from(at, off);
        p % OP == 0 && p < ops_len
    };
    let operand_ok = |at: u64, ty: u8, v: u32| match ty {
        IS_CONST => literal_at(at, v).is_some(),
        IS_CV => slot_ok(v, true),
        IS_TMP_VAR | IS_VAR => slot_ok(v, false),
        _ => true,
    };
    for (at, o) in ops.iter().enumerate() {
        let at = at as u64 * OP;
        // (The result's type may carry a smart branch's bits.)
        let result_ok = match o.result_type & (IS_CONST | IS_TMP_VAR | IS_VAR | IS_CV) {
            0 => true,
            IS_CV => slot_ok(o.result, true),
            IS_TMP_VAR | IS_VAR => slot_ok(o.result, false),
            _ => false,
        };
        if !result_ok || !operand_ok(at, o.op1_type, o.op1) || !operand_ok(at, o.op2_type, o.op2) {
            return false;
        }
        let targets_ok = match o.opcode {
            op::JMP | op::FAST_CALL => jump_ok(at, o.op1),
            op::JMPZ
            | op::JMPNZ
            | op::JMPZ_EX
            | op::JMPNZ_EX
            | op::JMP_SET
            | op::COALESCE
            | op::FE_RESET_R
            | op::FE_RESET_RW
            | op::JMP_NULL
            | op::BIND_INIT_STATIC_OR_JMP
            | op::JMP_FRAMELESS
            | op::ASSERT_CHECK => jump_ok(at, o.op2),
            op::CATCH if o.extended_value & 1 == 0 => jump_ok(at, o.op2),
            op::FE_FETCH_R | op::FE_FETCH_RW => jump_ok(at, o.extended_value),
            op::SWITCH_LONG | op::SWITCH_STRING | op::MATCH => {
                jump_ok(at, o.extended_value)
                    && o.op2_type == IS_CONST
                    && literal(at, o.op2)
                        .and_then(Value::as_array)
                        .is_some_and(|table| {
                            table.iter().all(|(_, v)| {
                                v.as_int()
                                    .and_then(|off| i32::try_from(off).ok())
                                    .is_some_and(|off| jump_ok(at, off as u32))
                            })
                        })
            }
            op::FRAMELESS_ICALL_0..=op::FRAMELESS_ICALL_3 => {
                (o.extended_value as usize) < crate::zend_execute::FLF_FUNCTIONS.len()
            }
            op::RETURN | op::RETURN_BY_REF | op::GENERATOR_CREATE => {
                o.op2_type == crate::zend_op::IS_UNUSED && o.op2 <= last_var
            }
            _ => true,
        };
        if !targets_ok {
            return false;
        }
    }
    let op_or_none = |n: u32| n == 0 || i64::from(n) < last;
    try_catch.iter().all(|tc| {
        i64::from(tc.try_op) < last
            && op_or_none(tc.catch_op)
            && op_or_none(tc.finally_op)
            && op_or_none(tc.finally_end)
    }) && live_range.iter().all(|lr| {
        lr.start <= lr.end
            && i64::from(lr.end) <= last
            && slot_ok(lr.var & !crate::zend_opcode::ZEND_LIVE_MASK, false)
    })
}

impl Codec for crate::opcode::StaticVarDecl {
    fn encode(&self, w: &mut Writer) -> EResult {
        let Self { name, init } = self;
        name.encode(w)?;
        init.encode(w)
    }

    fn decode(r: &mut Reader<'_>) -> DResult<Self> {
        Ok(Self {
            name: Codec::decode(r)?,
            init: Codec::decode(r)?,
        })
    }
}
