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
//! ([`CtLookup`]) and asked again. So is what the compiler is told of the
//! user functions, classes, class constants and methods declared before the
//! eval ([`Fact`]), which calls are bound by. A unit is only kept when a later eval can do without all else
//! a compile does: see [`keepable`]. As [`super::reuse`] does, a unit whose
//! closures are cached by their declaration runs once a request only.

use super::reuse;
use crate::compiler::{CompiledUnit, CtLookup};
use crate::func::flags;
use crate::vm::Vm;
use crate::zend_compile::{KnownMethod, KnownUser};
use php_runtime::{Kind, Value, ZStr};
use std::cell::RefCell;
use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::rc::Rc;

/// What the kept units may cost in all: past it, all are dropped.
const MAX_BUDGET: usize = 4 << 20;

/// The most units kept for one place (a function evaluating one of several
/// templates).
const MAX_PER_PLACE: usize = 32;

/// [`Vm::compile_settings`], the generations of the internal functions and
/// classes, and `precision` (the text of the float constants converted
/// while compiling).
type Inputs = (u64, u64, u64, i64);

/// What a compile asked about the code declared before it.
#[derive(PartialEq, Eq)]
enum Question {
    /// `CG(function_table)`, by lower-case name.
    Function(Box<[u8]>),
    /// `CG(class_table)`, by lower-case name.
    Class(Box<[u8]>),
    /// A constant of a class (lower-case) a fetch or a declaration's
    /// constant expression substitutes ([`super::ct_class_constant`]).
    DeclConstant(Box<[u8]>, Box<[u8]>),
    /// A method of a class to bind a call to, both lower-case.
    Method(Box<[u8]>, Box<[u8]>),
}

/// A [`Question`] and a hash of the answer the compiler got: only a hash,
/// because the answer names strings of the request. `None` for an answer
/// that is in the code itself and may not outlive the request (a string),
/// and for a question too long to keep ([`MAX_NAMES`]): no later answer is
/// the same as it.
#[derive(PartialEq, Eq)]
pub(super) struct Fact(Question, Option<u64>);

fn hashed(answer: impl FnOnce(&mut DefaultHasher)) -> Option<u64> {
    let mut h = DefaultHasher::new();
    answer(&mut h);
    Some(h.finish())
}

fn hash_names(names: &[ZStr], h: &mut DefaultHasher) {
    names.len().hash(h);
    for n in names {
        n.as_bytes().hash(h);
    }
}

fn function_answer(f: Option<&KnownUser>) -> Option<u64> {
    hashed(|h| {
        let Some(f) = f else { return };
        // (Every field: a new one is to be hashed too.)
        let KnownUser {
            num_args,
            last_var,
            t,
            ref_params,
            variadic,
            call_notice,
            names,
        } = f;
        (num_args, last_var, t, ref_params, variadic, call_notice).hash(h);
        hash_names(names, h);
    })
}

fn method_answer(m: Option<&KnownMethod>) -> Option<u64> {
    hashed(|h| {
        let Some(m) = m else { return };
        let KnownMethod {
            by_ref,
            variadic,
            internal,
            names,
        } = m;
        (by_ref, variadic, internal).hash(h);
        hash_names(names, h);
    })
}

fn constant_answer(v: Option<&Value>) -> Option<u64> {
    let Some(v) = v else { return Some(0) };
    match v.kind() {
        Kind::Null => hashed(|h| 1u8.hash(h)),
        Kind::Bool(b) => hashed(|h| (2u8, b).hash(h)),
        Kind::Int(i) => hashed(|h| (3u8, i).hash(h)),
        Kind::Float(f) => hashed(|h| (4u8, f.to_bits()).hash(h)),
        _ => None,
    }
}

/// The longest names a [`Fact`] copies: code asking for longer ones is not
/// kept, and its compile takes no memory for them.
const MAX_NAMES: usize = 1024;

impl Fact {
    fn new(question: impl FnOnce() -> Question, len: usize, answer: Option<u64>) -> Self {
        if len > MAX_NAMES {
            return Self(Question::Class(Box::default()), None);
        }
        Self(question(), answer)
    }

    pub(super) fn function(lc: &[u8], f: Option<&KnownUser>) -> Self {
        Self::new(
            || Question::Function(lc.into()),
            lc.len(),
            function_answer(f),
        )
    }

    pub(super) fn class(lc: &[u8], kind: u8) -> Self {
        Self::new(
            || Question::Class(lc.into()),
            lc.len(),
            Some(u64::from(kind)),
        )
    }

    pub(super) fn decl_constant(lc: &[u8], name: &[u8], v: Option<&Value>) -> Self {
        let len = lc.len() + name.len();
        Self::new(
            || Question::DeclConstant(lc.into(), name.into()),
            len,
            constant_answer(v),
        )
    }

    pub(super) fn method(lc: &[u8], m: &[u8], found: Option<&KnownMethod>) -> Self {
        let len = lc.len() + m.len();
        Self::new(
            || Question::Method(lc.into(), m.into()),
            len,
            method_answer(found),
        )
    }

    /// Whether the compiler would get the same answer now.
    fn holds(&self, vm: &Vm) -> bool {
        let class = |lc: &[u8]| vm.classes.get(lc);
        let now = match &self.0 {
            Question::Function(lc) => {
                function_answer(vm.functions.get(&**lc).and_then(super::known_user).as_ref())
            }
            Question::Class(lc) => Some(u64::from(super::class_kind(class(lc)))),
            Question::DeclConstant(lc, name) => constant_answer(
                class(lc)
                    .and_then(|c| super::ct_class_constant(c, name))
                    .as_ref(),
            ),
            Question::Method(lc, m) => {
                method_answer(class(lc).and_then(|c| super::bound_method(c, m)).as_ref())
            }
        };
        now.is_some() && now == self.1
    }
}

/// Adds what `fact` makes to `told`, once.
pub(super) fn note(told: Option<&Rc<RefCell<Vec<Fact>>>>, fact: impl FnOnce() -> Fact) {
    if let Some(told) = told {
        let fact = fact();
        let mut told = told.borrow_mut();
        if !told.contains(&fact) {
            told.push(fact);
        }
    }
}

/// What the compile of an eval asked for.
pub(crate) struct Asked {
    /// The constants.
    pub(super) constants: Vec<CtLookup>,
    /// Everything else.
    pub(super) facts: Vec<Fact>,
}

struct Entry {
    src: Rc<[u8]>,
    unit: Rc<CompiledUnit>,
    inputs: Inputs,
    constants: Box<[CtLookup]>,
    facts: Box<[Fact]>,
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
    let functions = &unit.decls.functions;
    unit.warnings.is_empty()
        && unit.meta.halt_offset.is_none()
        && unit.anon_end == unit.meta.anon_base
        && unit.hoisted_functions.is_empty()
        && unit.hoisted_classes.is_empty()
        && unit.decls.classes.is_empty()
        && unit.decls.const_attributes.is_empty()
        && unit.main.code.num_statics == 0
        && unit.main.code.zend.is_set()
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
    fn eval_inputs(&self) -> Option<Inputs> {
        // (An observer sees each compiled op array begin for the first
        // time.)
        if crate::observer::spec_observer() {
            return None;
        }
        Some((
            self.compile_settings()?,
            self.internal_fn_gen,
            self.internal_class_gen,
            self.precision,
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
                    (Some(now), Some(was)) => same_constant(&now, was),
                    _ => false,
                })
            || !e.facts.iter().all(|f| f.holds(self))
            || (!fresh
                && e.unit
                    .decls
                    .functions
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
        asked: Asked,
        cost: usize,
    ) {
        if !keepable(unit) || asked.facts.iter().any(|f| f.1.is_none()) {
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
            constants: asked.constants.into_boxed_slice(),
            facts: asked.facts.into_boxed_slice(),
            cost,
            request,
        });
        cache.bytes = (cache.bytes + cost).saturating_sub(freed);
    }

    /// The value of constant `name` where the compiler may substitute it:
    /// what [`Vm::ct_constants`]'s table holds, without the table, or the
    /// user constant's ([`Vm::ct_user_constant`]).
    fn ct_constant(&self, name: &[u8]) -> Option<Value> {
        if self.const_files.contains_key(name) {
            return self.ct_user_constant(name);
        }
        let v = self.constants.get(name)?;
        (v.ty_in(super::CT_CONSTANT_TYPES) && !self.deprecated_constants.contains_key(name))
            .then(|| v.clone())
    }

    /// How many evals are kept.
    #[cfg(test)]
    pub(crate) fn kept_evals(&self) -> usize {
        self.eval_cache.places.values().map(Vec::len).sum()
    }
}

#[cfg(test)]
mod tests {
    use crate::compiler::CompiledUnit;
    use crate::{Vm, VmOptions};
    use std::rc::Rc;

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

    /// Calls are bound by the functions and classes declared before: the
    /// code is kept for as long as those look the same to the compiler,
    /// and never with a class constant's string in it.
    #[test]
    fn what_the_compiler_was_told_is_asked_again() {
        let mut vm = Vm::new(&VmOptions::default(), Box::new(std::io::sink()));
        let code = "return function () { return [f(1), A::m(2), A::N]; };";
        // (The unit held, so that another one has another address.)
        let same = |a: &Option<Rc<CompiledUnit>>, b: &Option<Rc<CompiledUnit>>| matches!((a, b), (Some(a), Some(b)) if Rc::ptr_eq(a, b));
        let run = |vm: &mut Vm, decls: &str| {
            let src = format!("<?php {decls} $c = eval('{code}'); $c();");
            vm.run_script(src.as_bytes(), "main.php");
            let name = crate::ZStr::from("main.php(1) : eval()'d code");
            let found = vm.kept_eval(code.as_bytes(), &name);
            vm.request_reset();
            found
        };
        let f = "function f($a) {}";
        let a = "class A { const N = 1; static function m($a) {} }";
        let first = run(&mut vm, &format!("{f} {a}"));
        let again = run(&mut vm, &format!("{f} {a}"));
        assert!(same(&first, &again), "declared alike");
        for (decls, what) in [
            (
                format!("function f($a, $b = 1) {{ $c = 1; }} {a}"),
                "a larger frame",
            ),
            (format!("function f(...$a) {{}} {a}"), "a variadic function"),
            (
                format!("{f} class A {{ const N = 1; static function m($b) {{}} }}"),
                "a parameter's name",
            ),
        ] {
            let before = run(&mut vm, &format!("{f} {a}"));
            let other = run(&mut vm, &decls);
            assert!(other.is_some() && !same(&other, &before), "{what}");
        }
        // (A user class's constant is substituted, as C's
        // `zend_try_ct_eval_class_const` does: another value, another
        // compile.)
        let before = run(&mut vm, &format!("{f} {a}"));
        let other = run(&mut vm, &format!("{f} {}", a.replace("N = 1", "N = 2")));
        assert!(
            other.is_some() && !same(&other, &before),
            "a constant's value"
        );
        let text = crate::Value::Str(crate::ZStr::from("text"));
        assert!(super::Fact::decl_constant(b"a", b"N", Some(&text))
            .1
            .is_none());
        let long = vec![b'a'; super::MAX_NAMES + 1];
        assert!(super::Fact::class(&long, 0).1.is_none());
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
