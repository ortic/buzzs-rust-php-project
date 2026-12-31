// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! The compiled units of included files, kept for the rest of the request
//! so that including the same file again does not compile the same source
//! again.
//!
//! Without opcache php-src compiles a file at every `include` of it; a
//! test suite including a configuration or message file per test compiles
//! it hundreds of times. Compiling is deterministic in what it is given,
//! so a unit compiled from the same bytes of the same file, with the same
//! compiler inputs (the INI settings and builtins of
//! [`Vm::compile_fingerprint`], the same answer to every function the
//! compiler looked up), is the unit compiling it again would produce. It is
//! only kept when compiling it did nothing besides producing it that a
//! later include would have to repeat and cannot: no warning, no
//! `__halt_compiler()`, no anonymous class (named from a counter), no
//! declaration but closures, none of them a static closure that the
//! declaration caches (`ZEND_DECLARE_LAMBDA_FUNCTION`'s slot: the closures
//! of two compiles are two objects, those of one declaration one), no
//! static variable in the top-level code (whose values a new compile
//! starts afresh, and which a nested include of the same file still
//! running would share).
//!
//! Nothing a script can observe changes: the file is still opened and read
//! at every include (its bytes are compared), and the run-time caches a
//! kept unit carries were filled in the same request, whose classes and
//! functions are never removed.
//!
//! Memory: php-src frees an include's op array once it has run, and a kept
//! unit stays allocated (counted toward `memory_limit`, shown by
//! `memory_get_usage()`). So what the cache keeps is measured (the usage
//! its compile left, plus the source) and held to a small budget, a
//! sixteenth of `memory_limit` and at most [`MAX_BUDGET`]; past half of
//! `memory_limit` the cache is emptied and keeps nothing, so a script near
//! its limit runs with what php-src would have allocated.
//!
//! The cache is the thread's: each entry names the VM that compiled it
//! (its global symbol table, new with each request), and a new VM empties
//! it, so no VM runs a unit whose run-time caches name another's classes.

use crate::compiler::CompiledUnit;
use crate::func::{flags, Func, UserFunction};
use crate::vm::Vm;
use php_runtime::ZStr;
use rustc_hash::FxHashMap;
use std::cell::RefCell;
use std::rc::Rc;

/// The most the kept units may cost, whatever `memory_limit` is.
const MAX_BUDGET: usize = 4 << 20;

/// A kept unit and what it was compiled from.
struct Entry {
    /// The VM that compiled it ([`owner`]).
    owner: usize,
    /// What keeping it costs: the usage its compile left, and the source.
    cost: usize,
    src: Rc<[u8]>,
    unit: Rc<CompiledUnit>,
    /// [`Vm::compile_fingerprint`] when it was compiled.
    fingerprint: u64,
    skip_shebang: bool,
    ignore_other_files: bool,
    /// Every function and class the compiler looked up and what it found.
    lookups: Box<[Lookup]>,
}

#[derive(Default)]
struct Cache {
    /// By file name, as the include compiled it.
    entries: FxHashMap<Box<[u8]>, Entry>,
    /// The cost of the entries.
    bytes: usize,
    /// The files compiled once (most files are compiled once a request: a
    /// unit is recorded and kept from a file's second compile on).
    seen: rustc_hash::FxHashSet<Box<[u8]>>,
}

thread_local! {
    static CACHE: RefCell<Cache> = RefCell::new(Cache::default());
}

/// Forgets every kept unit (request shutdown: their run-time caches name
/// this request's classes and functions).
pub(crate) fn clear() {
    let entries = CACHE.with(|c| {
        let mut c = c.borrow_mut();
        c.bytes = 0;
        if c.entries.is_empty() && c.seen.is_empty() {
            return FxHashMap::default();
        }
        c.seen.clear();
        std::mem::take(&mut c.entries)
    });
    drop(entries);
}

/// The budget of the kept units under memory limit `limit`.
fn budget(limit: Option<usize>) -> usize {
    limit.map_or(MAX_BUDGET, |l| (l / 16).min(MAX_BUDGET))
}

/// Whether the request is past half of its memory limit: the cache is
/// then emptied and keeps nothing.
fn memory_tight() -> bool {
    php_memlimit::limit().is_some_and(|l| php_memlimit::usage() > l / 2)
}

/// The VM an entry belongs to: its monotonic request id, which no other
/// live or previous request shares.
fn owner(vm: &Vm) -> usize {
    usize::try_from(vm.request_id).unwrap_or(0)
}

/// Whether file `filename` is compiled again in this request (the second
/// time or later), noting that it is compiled.
pub(crate) fn compiled_before(filename: &[u8]) -> bool {
    CACHE.with(|c| {
        let mut c = c.borrow_mut();
        if c.seen.contains(filename) {
            return true;
        }
        // (The request's, not the script's.)
        php_memlimit::lasting(|| c.seen.insert(filename.into()));
        false
    })
}

/// A name the compiler looked up in `CG(function_table)` or
/// `CG(class_table)`, lower-case, and what it found as a number: 0 for
/// nothing, else the address of the function ([`identity`]) or class
/// ([`class_identity`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Lookup {
    /// A function.
    Function(Box<[u8]>, usize),
    /// A class.
    Class(Box<[u8]>, usize),
}

/// What a function lookup found, as a number: 0 for nothing, else the
/// address of the function.
pub(crate) fn identity(f: Option<&Func>) -> usize {
    match f {
        None => 0,
        Some(Func::User(u)) => crate::func::Fun::as_ptr(u) as usize,
        Some(Func::Builtin(b)) => Rc::as_ptr(b) as usize,
    }
}

/// What a class lookup found, as a number: 0 for nothing, else the
/// address of the class.
pub(crate) fn class_identity(c: Option<&Rc<crate::class::Class>>) -> usize {
    c.map_or(0, |c| Rc::as_ptr(c) as usize)
}

/// The function `lc` the compiler of file `filename` sees: all of them,
/// or with `ignore_other_files` only the user functions that file declared
/// (`ZEND_COMPILE_IGNORE_OTHER_FILES`, `zend_compile_ignore_function`).
pub(crate) fn visible<'v>(
    vm: &'v Vm,
    lc: &[u8],
    filename: &[u8],
    ignore_other_files: bool,
) -> Option<&'v Func> {
    vm.functions.get(lc).filter(|f| match f {
        Func::User(u) if ignore_other_files => u.code.filename.as_bytes() == filename,
        _ => true,
    })
}

/// Whether compiling `unit` did nothing a later include could not repeat
/// (see the module documentation).
fn reusable(unit: &CompiledUnit) -> bool {
    unit.warnings.is_empty()
        && unit.meta.halt_offset.is_none()
        && unit.anon_end == unit.meta.anon_base
        && unit.hoisted_functions.is_empty()
        && unit.hoisted_classes.is_empty()
        && unit.decls.classes.borrow().is_empty()
        && unit.decls.const_attributes.borrow().is_empty()
        && unit.main.code.num_statics == 0
        && unit
            .decls
            .functions
            .borrow()
            .iter()
            .all(|f| f.flags & flags::CLOSURE != 0 && !declaration_cached(f))
}

/// Whether closures of declaration `f` may be cached by it
/// (`Vm::make_closure`: a static closure binding no variable and without
/// static variables).
pub(crate) fn declaration_cached(f: &UserFunction) -> bool {
    f.flags & flags::STATIC != 0 && f.uses.is_empty() && f.code.num_statics == 0
}

impl Vm {
    /// [`Vm::compile_fingerprint`] with `precision`, which the text of
    /// float constants converted while compiling depends on: php-src
    /// without opcache compiles each include under the `precision` then in
    /// force. (opcache's caches leave it out: a script it cached keeps
    /// the text it was compiled with.)
    fn reuse_fingerprint(&mut self) -> Option<u64> {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.compile_fingerprint()?.hash(&mut h);
        self.precision.hash(&mut h);
        Some(h.finish())
    }

    /// The unit kept for file `filename` compiled from `src`, when every
    /// compiler input is still what it was. What compiling it did besides
    /// producing it is done again.
    pub(crate) fn reuse_unit(
        &mut self,
        src: &Rc<[u8]>,
        filename: &ZStr,
        skip_shebang: bool,
        ignore_other_files: bool,
    ) -> Option<Rc<CompiledUnit>> {
        let known = CACHE.with(|c| c.borrow().entries.contains_key(filename.as_bytes()));
        if !known {
            return None;
        }
        if memory_tight() {
            clear();
            return None;
        }
        let me = owner(self);
        let fingerprint = self.reuse_fingerprint()?;
        let unit = CACHE.with(|c| {
            let c = c.borrow();
            let e = c.entries.get(filename.as_bytes())?;
            let same = e.owner == me
                && e.fingerprint == fingerprint
                && e.skip_shebang == skip_shebang
                && e.ignore_other_files == ignore_other_files
                && (Rc::ptr_eq(&e.src, src) || *e.src == **src)
                && e.lookups.iter().all(|l| match l {
                    Lookup::Function(lc, id) => {
                        identity(visible(self, lc, filename.as_bytes(), ignore_other_files)) == *id
                    }
                    // (Recorded only by a compile that saw every class.)
                    Lookup::Class(lc, id) => class_identity(self.classes.get(&**lc)) == *id,
                })
                && self.ct_asked_holds(&e.unit);
            same.then(|| e.unit.clone())
        })?;
        for &i in &unit.meta.auto_globals {
            crate::auto_globals::note_compiled_index(i);
        }
        self.activate_compiled_auto_globals();
        if super::declares_anything(&unit) {
            self.units.push(unit.clone());
        }
        Some(unit)
    }

    /// Keeps `unit`, compiled from `src` of file `filename` with the
    /// function lookups `lookups`, when it can be reused and fits the
    /// budget; `compiled` is the usage its compile left.
    #[allow(clippy::too_many_arguments)] // the inputs an entry is checked by
    pub(crate) fn keep_unit(
        &mut self,
        src: &Rc<[u8]>,
        filename: &ZStr,
        skip_shebang: bool,
        ignore_other_files: bool,
        unit: &Rc<CompiledUnit>,
        lookups: Vec<Lookup>,
        compiled: usize,
    ) {
        if !reusable(unit) {
            return;
        }
        if memory_tight() {
            clear();
            return;
        }
        let cost = compiled.saturating_add(src.len());
        let cap = budget(php_memlimit::limit());
        let me = owner(self);
        let Some(fingerprint) = self.reuse_fingerprint() else {
            return;
        };
        let old = CACHE.with(|c| {
            let mut c = c.borrow_mut();
            let old = c.entries.remove(filename.as_bytes());
            if let Some(o) = &old {
                c.bytes -= o.cost;
            }
            if c.bytes.saturating_add(cost) > cap {
                return old;
            }
            c.bytes += cost;
            c.entries.insert(
                filename.as_bytes().into(),
                Entry {
                    owner: me,
                    cost,
                    src: src.clone(),
                    unit: unit.clone(),
                    fingerprint,
                    skip_shebang,
                    ignore_other_files,
                    lookups: lookups.into_boxed_slice(),
                },
            );
            old
        });
        // (Dropped outside the cache's borrow.)
        drop(old);
    }
}

#[cfg(test)]
mod tests {
    use crate::{Vm, VmOptions};
    use std::cell::RefCell;
    use std::io::Write;
    use std::rc::Rc;

    #[derive(Clone, Default)]
    struct Sink(Rc<RefCell<Vec<u8>>>);

    impl Write for Sink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.borrow_mut().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn kept(path: &std::path::Path) -> bool {
        let name = path.to_string_lossy();
        super::CACHE.with(|c| c.borrow().entries.contains_key(name.as_bytes()))
    }

    /// Files included again behave as freshly compiled ones: the closures
    /// of two includes are two objects with statics of their own, the
    /// top-level code's static variables start afresh, a function declared
    /// in between is called, a rewritten file runs its new code. Expected
    /// output from `php8.5 -n`. Only the files that can be reused are kept.
    #[test]
    fn included_again_as_compiled_again() {
        let dir = std::env::temp_dir().join(format!("php-vm-reuse-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let write = |name: &str, src: &str| std::fs::write(dir.join(name), src).expect("write");
        write(
            "sc.php",
            "<?php return function () { return static fn () => 1; };",
        );
        write("mainstatic.php", "<?php static $n = 0; return ++$n;");
        write(
            "cst.php",
            "<?php return function () { static $c = 0; return ++$c; };",
        );
        write(
            "call.php",
            "<?php $v = 1; try { byref($v); } catch (Error $e) { return $e->getMessage(); } return $v;",
        );
        write(
            "cfg.php",
            "<?php return ['a' => 1, 'f' => fn ($x) => $x * 2];",
        );
        write("warn.php", "<?php return (integer) 1;");
        let main = format!(
            "<?php $d = '{}';\n\
             $o1 = include \"$d/sc.php\"; $o2 = include \"$d/sc.php\"; var_dump($o1() === $o2());\n\
             for ($i = 0; $i < 3; $i++) {{ echo include \"$d/mainstatic.php\"; }} echo \"\\n\";\n\
             $c1 = include \"$d/cst.php\"; $c2 = include \"$d/cst.php\";\n\
             echo $c1(), $c1(), $c2(), $c2(), \"\\n\";\n\
             echo include \"$d/call.php\", \"\\n\";\n\
             eval('function byref(&$x) {{ $x = 2; }}');\n\
             echo include \"$d/call.php\", include \"$d/call.php\", \"\\n\";\n\
             for ($i = 0; $i < 3; $i++) {{ $c = include \"$d/cfg.php\"; echo $c['a'], $c['f']($i); }}\n\
             echo \"\\n\";\n\
             error_reporting(0); for ($i = 0; $i < 3; $i++) {{ echo include \"$d/warn.php\"; }}\n",
            dir.display()
        );
        let sink = Sink::default();
        let mut vm = Vm::new(&VmOptions::default(), Box::new(sink.clone()));
        vm.run_script(main.as_bytes(), "main.php");
        assert_eq!(
            String::from_utf8_lossy(&sink.0.borrow()),
            "bool(false)\n111\n1212\nCall to undefined function byref()\n22\n101214\n111"
        );
        // (What the request kept, while it is the VM's last: a new request
        // reuses nothing an earlier one kept. A file whose only
        // declarations are closures is kept by the VM's own script cache,
        // which serves it before it is compiled.)
        let cst = std::fs::canonicalize(dir.join("cst.php")).expect("path");
        assert!(
            kept(&dir.join("cst.php"))
                || vm
                    .script_cache
                    .contains_key(&php_runtime::ZStr::from(cst.to_string_lossy().as_ref())),
            "closures with static variables"
        );
        assert!(kept(&dir.join("call.php")), "a call by name");
        assert!(
            !kept(&dir.join("sc.php")),
            "a closure the declaration caches"
        );
        assert!(
            !kept(&dir.join("mainstatic.php")),
            "static variables at the top"
        );
        assert!(!kept(&dir.join("warn.php")), "a compile warning");
        // The file rewritten: its new code runs.
        write(
            "cfg.php",
            "<?php return ['a' => 7, 'f' => fn ($x) => $x * 3];",
        );
        sink.0.borrow_mut().clear();
        let again = format!(
            "<?php $d = '{}';\n\
             for ($i = 0; $i < 2; $i++) {{ $c = include \"$d/cfg.php\"; echo $c['a'], $c['f']($i); }}\n\
             $f1 = include \"$d/cfg.php\"; $f2 = include \"$d/cfg.php\"; var_dump($f1['f'] === $f2['f']);\n",
            dir.display()
        );
        vm.run_script(again.as_bytes(), "again.php");
        assert_eq!(
            String::from_utf8_lossy(&sink.0.borrow()),
            "7073bool(false)\n"
        );
        let in_script_cache = |name: &str| {
            let path = std::fs::canonicalize(dir.join(name)).expect("path");
            vm.script_cache
                .contains_key(&php_runtime::ZStr::from(path.to_string_lossy().as_ref()))
        };
        assert!(
            kept(&dir.join("cfg.php")) || in_script_cache("cfg.php"),
            "a file without declarations but closures"
        );
        vm.request_reset();
        assert!(!kept(&dir.join("cfg.php")), "kept past the request");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A kept unit's compile saw the functions other files declared
    /// (`zend_compile_call`'s `fbc`) and recorded what each lookup found,
    /// a function not declared included: the unit is reused while every
    /// lookup finds the same, not once one does not. Expected output from
    /// `php8.5 -n`.
    #[test]
    fn a_kept_unit_is_reused_while_its_lookups_hold() {
        let dir = std::env::temp_dir().join(format!("php-vm-reuse-lookups-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        std::fs::write(
            dir.join("lib.php"),
            "<?php function big($a) { return $a + 1; }",
        )
        .expect("write");
        let file = dir.join("use.php");
        let src = "<?php return big(1) . (function_exists('later') ? later() : '-') \
                   . (class_exists('K') ? K::v() : '-');";
        std::fs::write(&file, src).expect("write");
        let name = php_runtime::ZStr::from(file.to_string_lossy().as_ref());
        let entry = || {
            super::CACHE.with(|c| {
                c.borrow().entries.get(name.as_bytes()).map(|e| {
                    let found = |f: &[u8]| {
                        e.lookups.iter().find_map(|l| match l {
                            super::Lookup::Function(n, id) if **n == *f => Some(*id != 0),
                            _ => None,
                        })
                    };
                    let class_k = e.lookups.iter().find_map(|l| match l {
                        super::Lookup::Class(n, id) if **n == *b"k" => Some(*id != 0),
                        _ => None,
                    });
                    (Rc::as_ptr(&e.unit), found(b"big"), found(b"later"), class_k)
                })
            })
        };
        let d = dir.display();
        let sink = Sink::default();
        let mut vm = Vm::new(&VmOptions::default(), Box::new(sink.clone()));
        vm.run_script(
            format!("<?php require '{d}/lib.php'; for ($i = 0; $i < 2; $i++) echo include '{d}/use.php';")
                .as_bytes(),
            "a.php",
        );
        assert_eq!(String::from_utf8_lossy(&sink.0.borrow()), "2--2--");
        let (unit, big, later, class_k) = entry().expect("kept from the second compile");
        assert_eq!(
            (big, later, class_k),
            (Some(true), Some(false), Some(false))
        );
        let src: Rc<[u8]> = Rc::from(src.as_bytes());
        let reused = vm.reuse_unit(&src, &name, true, false);
        assert_eq!(
            reused.map(|u| Rc::as_ptr(&u)),
            Some(unit),
            "the lookups hold"
        );
        // `later` declared since: a lookup finds something else.
        let f = vm.functions.get(&b"big"[..]).cloned().expect("big");
        vm.functions.insert(php_runtime::ZStr::from("later"), f);
        assert!(
            vm.reuse_unit(&src, &name, true, false).is_none(),
            "`later` is declared"
        );
        // A new request reuses nothing an earlier one kept.
        vm.run_script(b"<?php", "b.php");
        assert!(entry().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The kept units' budget: a sixteenth of `memory_limit`, at most
    /// `MAX_BUDGET` (review of #48).
    #[test]
    fn the_budget_follows_the_memory_limit() {
        assert_eq!(super::budget(None), super::MAX_BUDGET);
        assert_eq!(super::budget(Some(16 << 20)), 1 << 20);
        assert_eq!(super::budget(Some(1 << 30)), super::MAX_BUDGET);
    }

    /// A unit one VM kept is never run by another VM of the same thread
    /// (whose classes and functions its run-time caches do not name): a
    /// new VM empties the cache, and an entry names its VM (review of #48).
    #[test]
    fn a_vm_never_runs_a_unit_another_vm_kept() {
        let dir = std::env::temp_dir().join(format!("php-vm-reuse-owner-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let file = dir.join("cfg.php");
        std::fs::write(&file, "<?php return ['k' => 'v'];").expect("write");
        let twice = format!(
            "<?php $f = '{}'; echo (include $f)['k'], (include $f)['k'];",
            file.display()
        );
        let owner_of_entry = || {
            let name = file.to_string_lossy();
            super::CACHE.with(|c| c.borrow().entries.get(name.as_bytes()).map(|e| e.owner))
        };
        let sink = Sink::default();
        let mut a = Vm::new(&VmOptions::default(), Box::new(sink.clone()));
        a.run_script(twice.as_bytes(), "a.php");
        assert_eq!(owner_of_entry(), Some(super::owner(&a)));
        let mut b = Vm::new(&VmOptions::default(), Box::new(sink.clone()));
        assert_eq!(owner_of_entry(), None, "a new VM empties the cache");
        a.run_script(twice.as_bytes(), "a.php");
        assert_eq!(owner_of_entry(), Some(super::owner(&a)));
        // `b` finds `a`'s entry, compiles the file itself and keeps its own.
        b.run_script(twice.as_bytes(), "b.php");
        assert_eq!(owner_of_entry(), Some(super::owner(&b)));
        assert_eq!(String::from_utf8_lossy(&sink.0.borrow()), "vvvvvv");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
