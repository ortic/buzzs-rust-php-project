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

use super::codec::{prealloc, Codec, DResult, DecodeError, EResult, EncodeError, Reader, Writer};
use crate::class::{
    AttributeInfo, ClassDecl, ClassKind, ConstDecl, ConstExpr, MethodDecl, PropDecl, PropHooks,
    TraitRule,
};
use crate::compiler::CompiledUnit;
use crate::func::{ClosureUse, UserFunction};
use crate::opcode::{Code, DeclTable, OpArray, ParamInfo};
use crate::persistence::{PersistentDeclarations, PreloadInfo};
use crate::types::{TypeDecl, TypeMember};
use crate::zend_compile::TryCatch;
use crate::zend_execute::OpArray as ZendOpArray;
use crate::zend_op::ZendOp;
use crate::zend_opcode::{LiveRange, OpBlock};
use php_runtime::{Owned, Value};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

/// Shared objects already written, by the address of their `Rc`, with
/// the id they were given.
#[derive(Default)]
struct Ids {
    map: rustc_hash::FxHashMap<usize, u32>,
    next: u32,
}

impl Ids {
    /// The id of `ptr` and whether it is new (its body must be written).
    fn get<T>(&mut self, ptr: *const T) -> (u32, bool) {
        let key = ptr as usize;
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
    tables: Ids,
    /// Tables referenced but not yet written.
    pending: Vec<(u32, Rc<DeclTable>)>,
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
            tables: Ids::default(),
            pending: Vec::new(),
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

    fn table(&mut self, table: &Rc<DeclTable>) {
        let (id, new) = self.tables.get(Rc::as_ptr(table));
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

    fn params(&mut self, params: &[ParamInfo]) -> EResult {
        self.w.count(params.len());
        for p in params {
            self.w.zstr(&p.name);
            self.w.bool(p.by_ref);
            self.w.bool(p.variadic);
            p.ty.encode(self.w)?;
            self.w.bool(p.has_default);
            p.default_text.encode(self.w)?;
            self.w.u32(p.promote);
            self.w.bool(p.sensitive);
            self.opt_expr(p.default_expr.as_ref())?;
            p.doc_comment.encode(self.w)?;
            self.attributes(&p.attributes)?;
        }
        Ok(())
    }

    fn code(&mut self, code: &Rc<Code>) -> EResult {
        let (id, new) = self.code.get(Rc::as_ptr(code));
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
        match code.zend.get() {
            None => self.w.u8(0),
            Some(oa) => {
                self.w.u8(1);
                self.zend_op_array(oa)?;
            }
        }
        Ok(())
    }

    /// An op array on C's ops (`zend_file_cache_serialize_op_array`): its
    /// ops as `pass_two` left them, without their handlers (each is set
    /// again when it is read back, as `zend_file_cache_unserialize_op_array`
    /// sets them), its literals with their `Z_EXTRA`, and its tables. What a
    /// request fills in (the run-time cache, the scope found) is not stored;
    /// a closure's copy, made when the closure is, is never kept.
    fn zend_op_array(&mut self, oa: &ZendOpArray) -> EResult {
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
            try_catch,
            live_range,
            decls,
            scope_lc,
            arg_info,
            has_type_hints,
            return_type,
            scope_ptr: _,
            closure_data,
            closure_obj,
            return_mask,
            static_variables,
            ref_args,
            statics_of,
            fn_flags,
            strict_types,
            returns_ref,
        } = oa;
        if !closure_data.is_null() || *closure_obj != 0 {
            return Err(EncodeError("a closure's op array in compiled data"));
        }
        self.w.u8(*ty);
        let ops = block.ops();
        self.w.count(ops.len());
        for o in ops {
            self.w.u8(o.opcode);
            self.w.u8(o.op1_type);
            self.w.u8(o.op2_type);
            self.w.u8(o.result_type);
            self.w.u32(o.op1);
            self.w.u32(o.op2);
            self.w.u32(o.result);
            self.w.u32(o.extended_value);
            self.w.u32(o.lineno);
        }
        let literals = block.literals();
        self.w.count(literals.len());
        for v in literals {
            v.encode(self.w)?;
            self.w.u32(u32::from(v.extra()));
        }
        vars.encode(self.w)?;
        self.w.u32(*last_var);
        self.w.u32(*t);
        self.w.zstr(filename);
        self.w.zstr(function_name);
        self.w.u32(*num_args);
        self.w.u32(*required_num_args);
        self.w.count(cache.len());
        self.w.count(try_catch.len());
        for tc in try_catch {
            self.w.u32(tc.try_op);
            self.w.u32(tc.catch_op);
            self.w.u32(tc.finally_op);
            self.w.u32(tc.finally_end);
        }
        self.w.count(live_range.len());
        for lr in live_range {
            self.w.u32(lr.var);
            self.w.u32(lr.start);
            self.w.u32(lr.end);
        }
        match decls {
            None => self.w.u8(0),
            Some(table) => {
                self.w.u8(1);
                self.table(table);
            }
        }
        scope_lc.encode(self.w)?;
        self.params(arg_info)?;
        self.w.bool(*has_type_hints);
        return_type.as_deref().cloned().encode(self.w)?;
        self.w.u32(*return_mask);
        static_variables.encode(self.w)?;
        self.w.u64(*ref_args);
        self.w.u32(*fn_flags);
        // Its static variables are those of the function whose code this
        // is (`static_variables_ptr`), found again when that is read back.
        self.w.bool(!statics_of.is_null());
        self.w.bool(*strict_types);
        self.w.bool(*returns_ref);
        Ok(())
    }

    fn function(&mut self, f: &Rc<UserFunction>) -> EResult {
        let (id, new) = self.functions.get(Rc::as_ptr(f));
        self.w.u32(id);
        if !new {
            return Ok(());
        }
        self.w.zstr(&f.name);
        self.params(&f.params)?;
        self.w.u32(f.required);
        f.return_type.encode(self.w)?;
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

    fn opt_function(&mut self, f: Option<&Rc<UserFunction>>) -> EResult {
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
            let functions = table.functions.borrow().clone();
            self.w.count(functions.len());
            for f in &functions {
                self.function(f)?;
            }
            let classes = table.classes.borrow().clone();
            self.w.count(classes.len());
            for c in &classes {
                self.class(c)?;
            }
            let attrs = table.const_attributes.borrow().clone();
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
        self.tables()
    }
}

/// Appends `unit` to `w`.
///
/// # Errors
/// When the unit holds a value without a compile-time form; such a unit
/// is not cached.
pub fn encode_unit(unit: &CompiledUnit, w: &mut Writer) -> EResult {
    Encoder::new(w).unit(unit)
}

/// Appends a preload image to `w`.
///
/// # Errors
/// When a declaration holds a value without a compile-time form.
pub(crate) fn encode_declarations(d: &PersistentDeclarations, w: &mut Writer) -> EResult {
    Encoder::new(w).declarations(d)
}

/// Objects decoded so far, by id; `None` while an object's body is
/// being read (a reference to it then would be a cycle).
struct Slots<T>(Vec<Option<Rc<T>>>);

impl<T> Default for Slots<T> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<T> Slots<T> {
    /// The object `id` refers to, or `None` when `id` is the next new
    /// one (its slot is then reserved and its body follows).
    fn lookup(&mut self, id: u32) -> DResult<Option<Rc<T>>> {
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

    fn fill(&mut self, id: u32, obj: Rc<T>) -> Rc<T> {
        self.0[id as usize] = Some(obj.clone());
        obj
    }
}

/// Reads a compiled unit.
struct Decoder<'r, 'a> {
    r: &'r mut Reader<'a>,
    functions: Slots<UserFunction>,
    code: Slots<Code>,
    classes: Slots<ClassDecl>,
    hooks: Slots<PropHooks>,
    attr_lists: Slots<Vec<AttributeInfo>>,
    /// Tables are created empty at first reference and filled later.
    tables: Vec<Rc<DeclTable>>,
    filled: Vec<bool>,
    /// C's op arrays whose static variables are their function's, by the
    /// address of the code that holds them: each attached when the
    /// function whose code it is has been read (`static_variables_ptr`).
    zend_pending: rustc_hash::FxHashMap<usize, Box<ZendOpArray>>,
}

impl<'r, 'a> Decoder<'r, 'a> {
    fn new(r: &'r mut Reader<'a>) -> Self {
        Decoder {
            r,
            functions: Slots::default(),
            code: Slots::default(),
            classes: Slots::default(),
            hooks: Slots::default(),
            attr_lists: Slots::default(),
            tables: Vec::new(),
            filled: Vec::new(),
            zend_pending: rustc_hash::FxHashMap::default(),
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

    fn table(&mut self) -> DResult<Rc<DeclTable>> {
        let idx = self.r.u32()? as usize;
        match idx.cmp(&self.tables.len()) {
            std::cmp::Ordering::Less => Ok(self.tables[idx].clone()),
            std::cmp::Ordering::Equal => {
                let t = Rc::new(DeclTable::default());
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
                source: None,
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

    fn params(&mut self) -> DResult<Vec<ParamInfo>> {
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
                default_expr: self.opt_expr()?,
                doc_comment: Option::decode(self.r)?,
                attributes: self.attributes()?,
            });
        }
        Ok(out)
    }

    fn code(&mut self) -> DResult<Rc<Code>> {
        let id = self.r.u32()?;
        if let Some(c) = self.code.lookup(id)? {
            return Ok(c);
        }
        let code = OpArray {
            cv_names: Vec::decode(self.r)?,
            num_statics: self.r.u32()?,
            static_vars: Vec::decode(self.r)?,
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
        let code = self.code.fill(id, Code::new(code));
        match zend {
            // Its function's static variables: attached with the function.
            Some((oa, true)) => {
                self.zend_pending.insert(Rc::as_ptr(&code) as usize, oa);
            }
            Some((oa, false)) => {
                let _ = code.zend.set(oa);
            }
            None => {}
        }
        Ok(code)
    }

    /// Reads what [`Encoder::zend_op_array`] wrote: the ops laid out as
    /// `pass_two` lays them out, each given its handler again
    /// (`zend_file_cache_unserialize_op_array`), every literal string
    /// interned as the compiler interns it (`zend_insert_literal`), the
    /// run-time cache empty. With it, whether its static variables are its
    /// function's (set when that function has been read).
    #[allow(clippy::too_many_lines)] // every field, in the order written
    fn zend_op_array(&mut self) -> DResult<(Box<ZendOpArray>, bool)> {
        let ty = self.r.u8()?;
        let n = self.r.count()?;
        let mut ops: Vec<ZendOp> = prealloc(n);
        for _ in 0..n {
            let opcode = self.r.u8()?;
            let op1_type = self.r.u8()?;
            let op2_type = self.r.u8()?;
            let result_type = self.r.u8()?;
            let op1 = self.r.u32()?;
            let op2 = self.r.u32()?;
            let result = self.r.u32()?;
            let extended_value = self.r.u32()?;
            let lineno = self.r.u32()?;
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
        let n = self.r.count()?;
        let mut literals: Vec<Value> = prealloc(n);
        for _ in 0..n {
            let v = Value::decode(self.r)?;
            let extra = u16::try_from(self.r.u32()?).map_err(|_| DecodeError("literal extra"))?;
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
        let mut vars: Vec<php_runtime::ZStr> = Vec::decode(self.r)?;
        for v in &mut vars {
            *v = std::mem::take(v).into_interned();
        }
        let last_var = self.r.u32()?;
        let t = self.r.u32()?;
        let filename = self.r.zstr()?;
        let function_name = self.r.zstr()?;
        let num_args = self.r.u32()?;
        let required_num_args = self.r.u32()?;
        let cache_len = self.r.count()?;
        let n = self.r.count()?;
        let mut try_catch = prealloc(n);
        for _ in 0..n {
            try_catch.push(TryCatch {
                try_op: self.r.u32()?,
                catch_op: self.r.u32()?,
                finally_op: self.r.u32()?,
                finally_end: self.r.u32()?,
            });
        }
        let n = self.r.count()?;
        let mut live_range = prealloc(n);
        for _ in 0..n {
            live_range.push(LiveRange {
                var: self.r.u32()?,
                start: self.r.u32()?,
                end: self.r.u32()?,
            });
        }
        let decls = match self.r.u8()? {
            0 => None,
            1 => Some(self.table()?),
            _ => return Err(DecodeError("invalid option tag")),
        };
        let scope_lc = Option::decode(self.r)?;
        let arg_info = self.params()?;
        let has_type_hints = self.r.bool()?;
        let return_type: Option<crate::types::TypeDecl> = Option::decode(self.r)?;
        let return_type = return_type.map(std::rc::Rc::new);
        let return_mask = self.r.u32()?;
        let static_variables = Vec::decode(self.r)?;
        let ref_args = self.r.u64()?;
        let fn_flags = self.r.u32()?;
        let statics = self.r.bool()?;
        let strict_types = self.r.bool()?;
        let returns_ref = self.r.bool()?;
        if ty != crate::zend_execute::ZEND_USER_FUNCTION
            || vars.len() != last_var as usize
            || !zend_ops_in_range(&ops, &literals, last_var, t, &try_catch, &live_range)
        {
            return Err(DecodeError(
                "C op operand, jump or range out of its op array",
            ));
        }
        let block = {
            let _persist = crate::zend_opcode::PersistImmutableLiterals::new(true);
            OpBlock::from_parts(&ops, literals)
        };
        // SAFETY: the block's ops, written only through this view, before
        // anything runs them.
        let ops = unsafe {
            std::slice::from_raw_parts_mut(block.ops().as_ptr().cast_mut(), block.ops().len())
        };
        if !crate::zend_execute::set_handlers(ops) {
            return Err(DecodeError("C op without a handler"));
        }
        let oa = ZendOpArray {
            ty,
            block,
            vars,
            last_var,
            t,
            filename,
            function_name,
            num_args,
            required_num_args,
            cache: (0..cache_len).map(|_| Cell::new(0)).collect(),
            cache_epoch: Cell::new(0),
            try_catch,
            live_range,
            decls,
            scope_lc,
            arg_info,
            has_type_hints,
            return_type,
            scope_ptr: Cell::new(0),
            closure_data: std::ptr::null(),
            closure_obj: 0,
            return_mask,
            static_variables,
            ref_args,
            statics_of: std::ptr::null(),
            fn_flags,
            strict_types,
            returns_ref,
        };
        Ok((Box::new(oa), statics))
    }

    fn function(&mut self) -> DResult<Rc<UserFunction>> {
        let id = self.r.u32()?;
        if let Some(f) = self.functions.lookup(id)? {
            return Ok(f);
        }
        let f = Rc::new(UserFunction {
            name: self.r.zstr()?,
            params: self.params()?,
            required: self.r.u32()?,
            return_type: Option::decode(self.r)?,
            flags: self.r.u32()?,
            code: self.code()?,
            line_start: self.r.u32()?,
            line_end: self.r.u32()?,
            doc_comment: Option::decode(self.r)?,
            statics: RefCell::new(Vec::new()),
            uses: Vec::decode(self.r)?,
            class_name: Option::decode(self.r)?,
            attributes: self.attributes()?,
            hook_prop: Option::decode(self.r)?,
            call_shape: crate::func::CallShape::default(),
        });
        // Its code's op array on C's ops, its static variables this
        // function's.
        if let Some(mut oa) = self.zend_pending.remove(&(Rc::as_ptr(&f.code) as usize)) {
            oa.statics_of = Rc::as_ptr(&f);
            let _ = f.code.zend.set(oa);
        }
        Ok(self.functions.fill(id, f))
    }

    fn opt_function(&mut self) -> DResult<Option<Rc<UserFunction>>> {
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
                lc_name: name.to_ascii_lowercase(),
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
            *table.functions.borrow_mut() = functions;
            *table.classes.borrow_mut() = classes;
            *table.const_attributes.borrow_mut() = attrs;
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
            },
            // Read back from the script cache.
            in_script_cache: Cell::new(true),
            clear_list: std::cell::RefCell::default(),
        };
        self.tables()?;
        self.zend_all_attached()?;
        Ok(unit)
    }
}

/// Reads a unit written by [`encode_unit`].
///
/// # Errors
/// When the input is truncated or malformed.
pub fn decode_unit(r: &mut Reader<'_>) -> DResult<CompiledUnit> {
    Decoder::new(r).unit()
}

/// Reads a preload image written by [`encode_declarations`].
///
/// # Errors
/// When the input is truncated or malformed.
pub(crate) fn decode_declarations(r: &mut Reader<'_>) -> DResult<PersistentDeclarations> {
    Decoder::new(r).declarations()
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

impl Codec for TypeDecl {
    fn encode(&self, w: &mut Writer) -> EResult {
        w.u32(self.mask);
        self.classes.encode(w)?;
        self.intersections.encode(w)?;
        w.bool(self.pure_intersection);
        self.members.encode(w)
    }
    fn decode(r: &mut Reader<'_>) -> DResult<Self> {
        Ok(TypeDecl {
            mask: r.u32()?,
            classes: Vec::decode(r)?,
            intersections: Vec::decode(r)?,
            pure_intersection: r.bool()?,
            members: Vec::decode(r)?,
            lc_cache: std::cell::OnceCell::new(),
            alias_ok: std::cell::RefCell::new([None, None]),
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
    const OP: i64 = size_of::<ZendOp>() as i64;
    const SLOT: i64 = size_of::<Value>() as i64;
    let last = ops.len() as i64;
    // `pass_two`'s block: the literals 16-byte aligned after the ops.
    let lit_base = (OP * last + 15) & !15;
    let first_slot = i64::from(crate::zend_op::ex_num_to_var(0));
    // A frame offset: a compiled variable's (`cv`), or any slot's.
    let slot_ok = |var: u32, cv: bool| {
        let off = i64::from(var) - first_slot;
        let slots = i64::from(last_var) + if cv { 0 } else { i64::from(t) };
        off >= 0 && off % SLOT == 0 && off / SLOT < slots
    };
    // The literal at byte offset `off` from op `at`.
    let literal = |at: i64, off: u32| -> Option<&Value> {
        let p = at * OP + i64::from(off as i32) - lit_base;
        if p < 0 || p % SLOT != 0 {
            return None;
        }
        literals.get(usize::try_from(p / SLOT).ok()?)
    };
    // The op at byte offset `off` from op `at`.
    let jump_ok = |at: i64, off: u32| {
        let p = at * OP + i64::from(off as i32);
        p >= 0 && p % OP == 0 && p / OP < last
    };
    let operand_ok = |at: i64, ty: u8, v: u32| match ty {
        IS_CONST => literal(at, v).is_some(),
        IS_CV => slot_ok(v, true),
        IS_TMP_VAR | IS_VAR => slot_ok(v, false),
        _ => true,
    };
    for (at, o) in ops.iter().enumerate() {
        let at = at as i64;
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
