// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! The compiled units of `eval()`'d code, kept so that evaluating the same
//! string at the same place again, in this request or a later one of the
//! same VM, does not compile it again.
//!
//! php-src compiles the string of an `eval()` each time (opcache does not
//! hook `zend_compile_string`). A template engine that evaluates its
//! compiled template on every request (`LightnCandy` in `MediaWiki`, which
//! keeps the PHP code in a cache) pays for that each time.
//!
//! What a compile of eval'd code depends on is its source, the name it
//! runs under (`FILE(LINE) : eval()'d code`), the settings of
//! [`Vm::compile_settings`], the internal functions and classes, and the
//! constants it substitutes: those are recorded with what they were
//! ([`CtLookup`]) and asked again. User functions and classes do not change
//! the code. A unit is only kept when a later eval can do without all else
//! a compile does: see [`keepable`]. As [`super::reuse`] does, a unit whose
//! closures are cached by their declaration runs once a request only.

use super::reuse;
use crate::compiler::{CompiledUnit, CtLookup};
use crate::func::flags;
use crate::vm::Vm;
use php_runtime::{Kind, Value, ZStr};
use std::collections::HashMap;
use std::rc::Rc;

/// What the kept units may cost in all: past it, all are dropped.
const MAX_BUDGET: usize = 4 << 20;

/// The most units kept for one place (a function evaluating one of several
/// templates).
const MAX_PER_PLACE: usize = 32;

struct Entry {
    src: Rc<[u8]>,
    unit: Rc<CompiledUnit>,
    /// [`Vm::compile_settings`] and the generations of the internal
    /// functions and classes.
    inputs: (u64, u64, u64),
    constants: Box<[CtLookup]>,
    /// The usage its compile left, and the source.
    cost: usize,
    /// The request ([`Vm::request_id`]) that last ran the unit.
    request: u64,
}

/// The kept units, by the name they are compiled under.
#[derive(Default)]
pub(crate) struct EvalCache {
    places: HashMap<ZStr, Vec<Entry>, rustc_hash::FxBuildHasher>,
    /// The cost of the units.
    bytes: usize,
}

/// Whether compiling `unit` did nothing a later eval cannot repeat: it
/// declares closures and nothing else (code that declares nothing is not
/// kept either: php-src frees it once it has run), warned of nothing, and
/// its top-level code has no static variables.
fn keepable(unit: &CompiledUnit) -> bool {
    let functions = unit.decls.functions.borrow();
    unit.warnings.is_empty()
        && unit.meta.halt_offset.is_none()
        && unit.anon_end == unit.meta.anon_base
        && unit.hoisted_functions.is_empty()
        && unit.hoisted_classes.is_empty()
        && unit.decls.classes.borrow().is_empty()
        && unit.decls.const_attributes.borrow().is_empty()
        && unit.main.code.num_statics == 0
        && unit.main.code.zend.get().is_some()
        && !functions.is_empty()
        && functions.iter().all(|f| f.flags & flags::CLOSURE != 0)
}

/// Whether `a` and `b` substitute the same (scalar) constant.
fn same_constant(a: &Value, b: &Value) -> bool {
    match (a.kind(), b.kind()) {
        (Kind::Null, Kind::Null) => true,
        (Kind::Bool(a), Kind::Bool(b)) => a == b,
        (Kind::Int(a), Kind::Int(b)) => a == b,
        (Kind::Float(a), Kind::Float(b)) => a.to_bits() == b.to_bits(),
        (Kind::Str(a), Kind::Str(b)) => a.as_bytes() == b.as_bytes(),
        _ => false,
    }
}

impl Vm {
    fn eval_inputs(&self) -> Option<(u64, u64, u64)> {
        // (An observer sees each compiled op array begin for the first
        // time.)
        if crate::observer::spec_observer() {
            return None;
        }
        Some((
            self.compile_settings()?,
            self.internal_fn_gen,
            self.internal_class_gen,
        ))
    }

    /// The unit kept for `src` evaluated as `filename`, made this request's
    /// as compiling it would have.
    pub(super) fn kept_eval(&mut self, src: &[u8], filename: &ZStr) -> Option<Rc<CompiledUnit>> {
        let at = self
            .eval_cache
            .places
            .get(filename)?
            .iter()
            .position(|e| *e.src == *src)?;
        let inputs = self.eval_inputs()?;
        let e = &self.eval_cache.places.get(filename)?[at];
        let fresh = e.request != self.request_id;
        if e.inputs != inputs
            || !e
                .constants
                .iter()
                .all(|(name, was)| match (self.ct_constant(name), was) {
                    (None, None) => true,
                    (Some(now), Some(was)) => same_constant(now, was),
                    _ => false,
                })
            || (!fresh
                && e.unit
                    .decls
                    .functions
                    .borrow()
                    .iter()
                    .any(|f| reuse::declaration_cached(f)))
        {
            return None;
        }
        let unit = e.unit.clone();
        if fresh {
            // The run-time caches name the classes of the request before.
            unit.clear_runtime_caches();
            let id = self.request_id;
            if let Some(e) = self
                .eval_cache
                .places
                .get_mut(filename)
                .and_then(|p| p.get_mut(at))
            {
                e.request = id;
            }
        }
        self.install_cached_unit(&unit, filename).then_some(unit)
    }

    /// Keeps `unit`, compiled from `src` evaluated as `filename`, when it
    /// can be used again; `cost` is the usage its compile left.
    pub(super) fn keep_eval(
        &mut self,
        src: &Rc<[u8]>,
        filename: &ZStr,
        unit: &Rc<CompiledUnit>,
        constants: Vec<CtLookup>,
        cost: usize,
    ) {
        if !keepable(unit) {
            return;
        }
        let Some(inputs) = self.eval_inputs() else {
            return;
        };
        let cost = cost.saturating_add(src.len());
        let cap = php_memlimit::limit().map_or(MAX_BUDGET, |l| (l / 16).min(MAX_BUDGET));
        if cost > cap {
            return;
        }
        if self.eval_cache.bytes + cost > cap {
            self.eval_cache = EvalCache::default();
        }
        let request = self.request_id;
        let cache = &mut self.eval_cache;
        let place = cache.places.entry(filename.clone()).or_default();
        // (One for these inputs takes the place of one for others.)
        let mut freed = 0;
        place.retain(|e| {
            let other = *e.src != **src;
            if !other {
                freed += e.cost;
            }
            other
        });
        if place.len() >= MAX_PER_PLACE {
            freed += place.remove(0).cost;
        }
        place.push(Entry {
            src: src.clone(),
            unit: unit.clone(),
            inputs,
            constants: constants.into_boxed_slice(),
            cost,
            request,
        });
        cache.bytes = (cache.bytes + cost).saturating_sub(freed);
    }

    /// The value of constant `name` where the compiler may substitute it:
    /// what [`Vm::ct_constants`]'s table holds, without the table.
    fn ct_constant(&self, name: &[u8]) -> Option<&Value> {
        let v = self.constants.get(name)?;
        (v.ty_in(super::CT_CONSTANT_TYPES)
            && !self.user_constants.iter().any(|n| n.as_bytes() == name)
            && !self.deprecated_constants.contains_key(name))
        .then_some(v)
    }

    /// How many evals are kept.
    #[cfg(test)]
    pub(crate) fn kept_evals(&self) -> usize {
        self.eval_cache.places.values().map(Vec::len).sum()
    }
}

#[cfg(test)]
mod tests {
    use crate::{Vm, VmOptions};

    fn kept_after(vm: &mut Vm, src: &str) -> usize {
        vm.run_script(src.as_bytes(), "main.php");
        let n = vm.kept_evals();
        vm.request_reset();
        n
    }

    /// Only code that declares closures and nothing else is kept, past the
    /// request too, and it is found again.
    #[test]
    fn what_is_kept() {
        let mut vm = Vm::new(&VmOptions::default(), Box::new(std::io::sink()));
        assert_eq!(kept_after(&mut vm, "<?php eval('return 1;');"), 0);
        assert_eq!(kept_after(&mut vm, "<?php eval('function f() {}');"), 0);
        assert_eq!(
            kept_after(&mut vm, "<?php eval('class A {} return function () {};');"),
            0
        );
        assert_eq!(
            kept_after(
                &mut vm,
                "<?php eval('static $n = 0; return function () {};');"
            ),
            0
        );
        assert_eq!(
            kept_after(
                &mut vm,
                "<?php eval('$x = (integer) 1; return fn () => 1;');"
            ),
            0,
            "a compile warning"
        );
        let two = "<?php foreach ([1, 2, 1] as $n) { eval(\"return fn () => $n;\"); }";
        assert_eq!(kept_after(&mut vm, two), 2);
        assert_eq!(kept_after(&mut vm, two), 2);
        let name = crate::ZStr::from("main.php(1) : eval()'d code");
        assert!(vm.kept_eval(b"return fn () => 1;", &name).is_some());
        assert!(vm.kept_eval(b"return fn () => 3;", &name).is_none());
        // Compiled with other settings.
        let mut diag = Vec::new();
        let _ = vm.ini.ini_set("zend.assertions", b"0", &mut diag);
        assert!(vm.kept_eval(b"return fn () => 1;", &name).is_none());
    }

    /// A constant the code substituted that has another value since.
    #[test]
    fn a_substituted_constant_is_asked_again() {
        let mut vm = Vm::new(&VmOptions::default(), Box::new(std::io::sink()));
        let key = crate::ZStr::from("SOME_INTERNAL");
        vm.constants.insert(key.clone(), php_runtime::Value::Int(1));
        let code = "return fn () => SOME_INTERNAL;";
        assert_eq!(kept_after(&mut vm, &format!("<?php eval('{code}');")), 1);
        let name = crate::ZStr::from("main.php(1) : eval()'d code");
        assert!(vm.kept_eval(code.as_bytes(), &name).is_some());
        vm.constants.insert(key.clone(), php_runtime::Value::Int(2));
        assert!(vm.kept_eval(code.as_bytes(), &name).is_none());
        vm.constants.remove(&key);
        assert!(vm.kept_eval(code.as_bytes(), &name).is_none());
    }
}
