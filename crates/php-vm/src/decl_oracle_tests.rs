// Rust port: Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// SPDX-License-Identifier: BSD-3-Clause
//
// Test-only code: the oracle helper is deliberately one long function and
// pairs `old_*`/`new_*` bindings so a failing assert names both sides.
#![allow(clippy::too_many_lines, clippy::similar_names)]

//! The stage-2 oracle of the #61 single-compile merge: the C-ops pass's
//! [`DeclRecorder`] must describe the same declarations as the old
//! declarations compiler's [`DeclTable`] — the same functions, closures,
//! classes and anonymous classes, by name, line and join key, and the same
//! set of early-bound classes.
//!
//! Each fixture compiles the same source twice: once through
//! [`compiler::compile`] (the old pass, whose `CompiledUnit` is what
//! production runs on today) and once through
//! [`ZendCompile::compile_script_env`] with the lookups `crate::include`
//! builds from the old unit — the environment the C-ops pass runs in when
//! its declarations come from an old unit. The two declaration records are
//! then compared.
//!
//! Comparison is per multiset of (name, line): the record's order mirrors
//! the table's (nested declarations pushed as they compile, before the
//! enclosing declaration's own record), but a method body's nested
//! declarations may land in a different position between the two compilers,
//! so order is asserted only where both compilers' order is pinned down by
//! the fixtures themselves.

use super::*;
use crate::compiler::{self, CompileOptions, CompiledUnit};
use std::rc::Rc;

/// Compiles `src` through both compilers and returns the parsed AST, the old
/// unit, the C-ops pass's record, and the C-ops compiled method/hook op arrays
/// `(class_name, method_or_hook_label, op_array)` for `localize_decls` tests.
fn oracle_full(
    src: &str,
) -> (
    php_parser::ast::Program,
    CompiledUnit,
    DeclRecorder,
    Vec<(Vec<u8>, Vec<u8>, Box<crate::zend_execute::OpArray>)>,
) {
    let program =
        php_parser::parse(src.as_bytes(), &php_parser::ParseOptions::default()).expect("parses");
    let opts = CompileOptions {
        filename: "t.php".into(),
        ..CompileOptions::default()
    };
    let unit = compiler::compile(&program, Rc::from(src.as_bytes()), opts).expect("old compiler");

    // The lookups the C-ops pass runs with in production, built from the
    // old unit's table exactly as `crate::include` builds them.
    let class_decl = {
        let table: Vec<(Vec<u8>, u32)> = unit
            .decls
            .classes
            .borrow()
            .iter()
            .map(|d| (d.name.as_bytes().to_ascii_lowercase(), d.line_start))
            .collect();
        // (A name and line two declarations share (`class A {}; class A
        // {}`): told apart by their order, the statements being compiled in
        // the order they were declared.)
        let asked: std::cell::RefCell<Vec<(Vec<u8>, u32, usize)>> =
            std::cell::RefCell::new(Vec::new());
        ClassDeclLookup(Rc::new(move |lc: &[u8], line: u32| {
            let found: Vec<usize> = table
                .iter()
                .enumerate()
                .filter(|(_, (n, l))| n == lc && *l == line)
                .map(|(i, _)| i)
                .collect();
            let i = match found.as_slice() {
                [] => return None,
                [i] => *i,
                many => {
                    let mut asked = asked.borrow_mut();
                    let nth = match asked.iter_mut().find(|(n, l, _)| n == lc && *l == line) {
                        Some(e) => {
                            e.2 += 1;
                            e.2
                        }
                        None => {
                            asked.push((lc.to_vec(), line, 0));
                            0
                        }
                    };
                    many[nth % many.len()]
                }
            };
            u32::try_from(i).ok()
        }))
    };
    let closure_decl = {
        let funcs = unit.decls.functions.borrow();
        let table: Vec<(u32, u32, Vec<(Vec<u8>, bool, bool)>, ZStr)> = unit
            .decls
            .closure_starts
            .borrow()
            .iter()
            .filter_map(|&(start, i)| {
                let f = funcs.get(i as usize)?;
                let uses = f
                    .uses
                    .iter()
                    .map(|u| (u.name.as_bytes().to_vec(), u.by_ref, u.implicit))
                    .collect();
                Some((start, i, uses, f.name.clone()))
            })
            .collect();
        drop(funcs);
        ClosureDeclLookup(Rc::new(move |start: u32| {
            table
                .iter()
                .find(|(s, _, _, _)| *s == start)
                .map(|(_, i, u, n)| (*i, u.clone(), n.clone()))
        }))
    };
    let func_decl = {
        let table: Vec<(Vec<u8>, u32)> = unit
            .decls
            .functions
            .borrow()
            .iter()
            .map(|f| (f.name.as_bytes().to_ascii_lowercase(), f.line_start))
            .collect();
        ClassDeclLookup(Rc::new(move |lc: &[u8], line: u32| {
            let mut found = table
                .iter()
                .enumerate()
                .filter(|(_, (n, l))| n == lc && *l == line);
            let (i, _) = found.next()?;
            if found.next().is_some() {
                return None;
            }
            u32::try_from(i).ok()
        }))
    };
    let anon_class = {
        let classes = unit.decls.classes.borrow();
        let table: Vec<(u32, Vec<u8>, Option<Vec<u8>>)> = unit
            .decls
            .anon_class_starts
            .borrow()
            .iter()
            .filter_map(|&(start, i)| {
                let d = classes.get(i as usize)?;
                let parent = d.parent.as_ref().map(|p| p.as_bytes().to_ascii_lowercase());
                Some((start, d.name.as_bytes().to_vec(), parent))
            })
            .collect();
        drop(classes);
        AnonClassLookup(Rc::new(move |start: u32| {
            table
                .iter()
                .find(|(s, _, _)| *s == start)
                .map(|(_, n, p)| (n.clone(), p.clone()))
        }))
    };
    let early_bound = {
        let classes = unit.decls.classes.borrow();
        let hoisted: Vec<(Vec<u8>, u32)> = unit
            .hoisted_classes
            .iter()
            .filter_map(|&i| classes.get(i as usize))
            .map(|d| (d.name.as_bytes().to_ascii_lowercase(), d.line_start))
            .collect();
        ClassDeclLookup(Rc::new(move |lc: &[u8], line: u32| {
            hoisted
                .iter()
                .position(|(n, l)| n == lc && *l == line)
                .map(|_| 0u32)
        }))
    };

    let mut env = ZendCompile::env(
        None,
        None,
        Some(ZStr::from("t.php")),
        None,
        Some(class_decl),
        None,
    );
    env.closure_decl = Some(closure_decl);
    env.func_decl = Some(func_decl);
    env.anon_class = Some(anon_class);
    env.early_bound = Some(early_bound);

    // The merge hub's method + hook pass (`crate::include`'s `zend_compile_file`).
    let mut method_oas = Vec::new();
    let mut fenv = env.method_env();
    fenv.declared = std::rc::Rc::new(file_functions(&program.statements));
    let anon = file_anon_classes(&program.statements);
    let mut classes: Vec<(php_parser::ast::ClassDecl, NsCtx, Option<u32>)> = Vec::new();
    let known: Vec<usize> = file_classes(&program.statements)
        .iter()
        .filter_map(|(st, ..)| match &st.kind {
            php_parser::ast::StmtKind::Class(d) => {
                Some(std::ptr::from_ref::<php_parser::ast::ClassDecl>(&**d) as usize)
            }
            _ => None,
        })
        .collect();
    for (st, ns, _top) in file_classes(&program.statements) {
        if let php_parser::ast::StmtKind::Class(d) = &st.kind {
            classes.push(((**d).clone(), ns, None));
        }
    }
    for (d, ns) in file_inner_classes(&program.statements, &known) {
        classes.push((d, ns, None));
    }
    for (d, ns) in anon {
        let start = d.span.start;
        classes.push((d, ns, Some(start)));
    }
    for (d, ns, anon_start) in classes {
        let is_trait = d.kind == php_parser::ast::ClassKind::Trait;
        let found = if let Some(start) = anon_start {
            unit.decls
                .anon_class_starts
                .borrow()
                .iter()
                .find(|(s, _)| *s == start)
                .and_then(|(_, i)| unit.decls.classes.borrow().get(*i as usize).cloned())
                .map(|decl| decl.name.as_bytes().to_vec())
        } else {
            d.name.as_ref().map(|name| ns.prefix_with_ns(&name.name))
        };
        let Some(full) = found else { continue };
        let lc = full.to_ascii_lowercase();
        let mut menv = fenv.method_env();
        menv.ns = ns;
        menv.class_name = Some(ZStr::from(full.clone()));
        menv.in_trait = is_trait;
        menv.ticks = file_ticks_at(&program.statements, d.span.start);
        let class_methods = ClassMethods::default();
        menv.class_methods = class_methods.clone();
        let class_consts = ClassConsts::default();
        menv.class_consts = class_consts.clone();
        let mut hooked: Vec<(
            &[u8],
            Option<&php_parser::ast::Type>,
            &[php_parser::ast::PropertyHook],
        )> = Vec::new();
        for m in &d.members {
            match &m.kind {
                php_parser::ast::ClassMemberKind::Const(_) if is_trait => continue,
                php_parser::ast::ClassMemberKind::Const(g) => {
                    let deprecated = menv.has_deprecated_attribute(&g.attributes);
                    for c in &g.consts {
                        let value = menv.class_const_value(&c.value, g.ty.as_ref());
                        class_consts.borrow_mut().push(ClassConstCt {
                            name: c.name.name.to_vec(),
                            value,
                            deprecated,
                        });
                    }
                    continue;
                }
                php_parser::ast::ClassMemberKind::EnumCase(ec) => {
                    class_consts.borrow_mut().push(ClassConstCt {
                        name: ec.name.name.to_vec(),
                        value: None,
                        deprecated: false,
                    });
                    continue;
                }
                php_parser::ast::ClassMemberKind::Property(pg) => {
                    for p in &pg.props {
                        if let Some(h) = &p.hooks {
                            hooked.push((&p.name.name[..], pg.ty.as_ref(), h));
                        }
                    }
                    continue;
                }
                _ => {}
            }
            let php_parser::ast::ClassMemberKind::Method(md) = &m.kind else {
                continue;
            };
            for p in &md.params {
                if let Some(h) = &p.hooks {
                    hooked.push((&p.name.name[..], p.ty.as_ref(), h));
                }
            }
            let call_notice = menv.has_call_attribute(&md.attributes);
            class_methods.borrow_mut().push(ClassMethod {
                lc: md.name.name.to_ascii_lowercase(),
                bound: md.modifiers.intersects(
                    php_parser::ast::Modifiers::PRIVATE | php_parser::ast::Modifiers::FINAL,
                ),
                ref_params: (
                    md.params.iter().map(|p| p.by_ref).collect(),
                    md.params.last().is_some_and(|p| p.variadic),
                ),
                names: crate::zend_compile::param_names(&md.params),
                on_zend: !call_notice,
            });
            reset_unsupported();
            if let Ok(mut mc) = menv.compile_method(&lc, md) {
                fenv.merge_record(mc.take_record());
                menv.anon_next = mc.anon_next;
                let mut nested = Vec::new();
                if let Some(oa) =
                    crate::zend_execute::build_op_array(mc, &ZStr::from("t.php"), &mut nested)
                {
                    method_oas.push((full.clone(), md.name.name.to_vec(), oa));
                }
            }
        }
        for (pname, ty, hooks) in hooked {
            for h in hooks {
                let Some(md) = hook_as_method(pname, ty, h) else {
                    continue;
                };
                reset_unsupported();
                if let Ok(mut mc) = menv.compile_method(&lc, &md) {
                    fenv.merge_record(mc.take_record());
                    menv.anon_next = mc.anon_next;
                    let mut nested = Vec::new();
                    if let Some(oa) =
                        crate::zend_execute::build_op_array(mc, &ZStr::from("t.php"), &mut nested)
                    {
                        method_oas.push((full.clone(), md.name.name.to_vec(), oa));
                    }
                }
            }
        }
        fenv.anon_next = menv.anon_next;
    }
    env.merge_record(fenv.take_record());
    env.anon_next = fenv.anon_next;

    let mut c = ZendCompile::compile_script_env(&program.statements, env).expect("C-ops compiles");
    (program, unit, c.take_record(), method_oas)
}

/// Compiles `src` through both compilers and returns the old unit and the
/// C-ops pass's record.
fn oracle(src: &str) -> (CompiledUnit, DeclRecorder) {
    let (_, unit, rec, _) = oracle_full(src);
    (unit, rec)
}

/// Asserts the two compilers recorded the same declarations for `src`.
fn assert_oracle(src: &str) {
    let (unit, rec) = oracle(src);

    // Functions (named, closures; methods live in their `ClassDecl`): the
    // old table's (lower-cased name, first line) against the records'.
    let old_fns: Vec<(Vec<u8>, u32)> = unit
        .decls
        .functions
        .borrow()
        .iter()
        .map(|f| (f.name.as_bytes().to_ascii_lowercase(), f.line_start))
        .collect();
    let new_fns: Vec<(Vec<u8>, u32)> = rec
        .functions
        .iter()
        .map(|r| (r.lc.to_ascii_lowercase(), r.line))
        .collect();
    let mut a = old_fns.clone();
    let mut b = new_fns.clone();
    a.sort();
    b.sort();
    assert_eq!(a, b, "functions differ");

    // Classes: name (declared case), first line, and whether the old unit
    // hoisted it (`hoisted_classes`) — the record's `early_bound`.
    let old_cls: Vec<(Vec<u8>, u32, bool)> = unit
        .decls
        .classes
        .borrow()
        .iter()
        .enumerate()
        .map(|(i, d)| {
            (
                d.name.as_bytes().to_vec(),
                d.line_start,
                unit.hoisted_classes.contains(&(i as u32)),
            )
        })
        .collect();
    let new_cls: Vec<(Vec<u8>, u32, bool)> = rec
        .classes
        .iter()
        .map(|c| (c.name.clone(), c.line, c.early_bound))
        .collect();
    let mut a = old_cls.clone();
    let mut b = new_cls.clone();
    a.sort();
    b.sort();
    assert_eq!(a, b, "classes differ");

    // `closure_starts`: each closure's start byte joined to its name.
    let old_cs: Vec<(u32, Vec<u8>)> = unit
        .decls
        .closure_starts
        .borrow()
        .iter()
        .map(|&(start, i)| {
            (
                start,
                unit.decls.functions.borrow()[i as usize]
                    .name
                    .as_bytes()
                    .to_ascii_lowercase(),
            )
        })
        .collect();
    let new_cs: Vec<(u32, Vec<u8>)> = rec
        .closure_starts
        .iter()
        .map(|&(start, i)| (start, rec.functions[i].lc.to_ascii_lowercase()))
        .collect();
    let mut a = old_cs.clone();
    let mut b = new_cs.clone();
    a.sort();
    b.sort();
    assert_eq!(a, b, "closure_starts differ");

    // `anon_class_starts`: each anonymous class's start byte joined to its
    // (generated) name.
    let old_acs: Vec<(u32, Vec<u8>)> = unit
        .decls
        .anon_class_starts
        .borrow()
        .iter()
        .map(|&(start, i)| {
            (
                start,
                unit.decls.classes.borrow()[i as usize]
                    .name
                    .as_bytes()
                    .to_vec(),
            )
        })
        .collect();
    let new_acs: Vec<(u32, Vec<u8>)> = rec
        .anon_class_starts
        .iter()
        .map(|&(start, i)| (start, rec.classes[i].name.clone()))
        .collect();
    let mut a = old_acs.clone();
    let mut b = new_acs.clone();
    a.sort();
    b.sort();
    assert_eq!(a, b, "anon_class_starts differ");

    // `const_attributes`: one entry per attributed `const` statement in
    // both (the C-ops pass records placeholders; the lists' contents are
    // the AST's, sourced in stage 3).
    assert_eq!(
        unit.decls.const_attributes.borrow().len(),
        rec.const_attributes.len(),
        "const_attributes count differs"
    );
}

#[test]
fn oracle_top_level_and_nested_functions() {
    assert_oracle(
        r#"<?php
function Alpha($x) { return $x; }
if (Alpha(1)) { $y = 1; }
function Beta() { return 1; }
{
    function InBlock() { return 2; }
}
function Outer() {
    function Inner() { return 3; }
    return Inner();
}
"#,
    );
}

#[test]
fn oracle_closures_and_arrow_functions() {
    assert_oracle(
        r#"<?php
$a = 1;
$f = function ($x) use ($a) { return $x + $a; };
$g = function () {
    $b = 2;
    return function ($y) use ($b) { return $y; };
};
$h = fn($z) => $z * 2;
$i = static function () { return 4; };
$j = function () { return function () { return 5; }; };
"#,
    );
}

#[test]
fn oracle_classes_and_conditions() {
    assert_oracle(
        r#"<?php
class Base {
    public const C = 1;
    public function m() { return self::C; }
}
class Child extends Base {
    public function m() { return parent::m(); }
}
interface Iface {
    public function im();
}
trait Tr {
    public function tm() { return 5; }
}
class UsesT {
    use Tr;
}
if (true) {
    class Cond {
        public static function s() { return 6; }
    }
}
"#,
    );
}

#[test]
fn oracle_anonymous_classes() {
    assert_oracle(
        r#"<?php
class B {
    public function x() { return 1; }
}
$o = new class extends B {
    public function y() { return 2; }
};
$p = new class {
    public function z() { return 3; }
};
"#,
    );
}

#[test]
fn oracle_namespaced_with_attributed_const() {
    assert_oracle(
        r#"<?php
namespace N;
const A = 1;
#[Attr]
const B = 2;
function f() {}
class C {}
if (true) {
    class D {}
}
$x = 1;
$m = function () use ($x) {};
"#,
    );
}

#[test]
fn oracle_class_inside_function_and_method_closure() {
    assert_oracle(
        r#"<?php
function make() {
    class Inner {
        public function q() { return 1; }
    }
    return new Inner();
}
class K {
    public function r() {
        $x = 1;
        return function () use ($x) { return $x; };
    }
}
"#,
    );
}

/// The stage-3 record-order probe: `assert_oracle` above compares a sorted
/// multiset, because the harness replica merges a method body's declarations
/// after the enclosing class's own record, while the old compiler appends a
/// declaration to the unit table the moment its statement finishes — inside
/// the class statement, for a method-body one. The declaration builder
/// (`crate::decl_builder`) has to reproduce the old compiler's table order
/// exactly: a closure's emitted `ZEND_DECLARE_FUNCTION` operand is the unit
/// index the C-ops pass looked up, and the builder's `place_table` asserts
/// each record's `idx` equals its position. This probe prints the two orders
/// side by side (no sorting) on fixtures that exercise every nesting shape,
/// so the builder's contract is decided by observation, not assumption.
fn order_probe(label: &str, src: &str) {
    let (unit, rec) = oracle(src);
    let decls = unit.decls.functions.borrow();
    let old: Vec<String> = decls
        .iter()
        .enumerate()
        .map(|(i, f)| {
            format!(
                "{i}: fn {}",
                String::from_utf8_lossy(&f.name).to_ascii_lowercase()
            )
        })
        .chain(
            unit.decls
                .classes
                .borrow()
                .iter()
                .enumerate()
                .map(|(i, c)| format!("{i}: class {}", String::from_utf8_lossy(&c.name))),
        )
        .collect();
    let new: Vec<String> = rec
        .functions
        .iter()
        .map(|f| format!("fn {}", String::from_utf8_lossy(&f.lc)))
        .chain(
            rec.classes
                .iter()
                .map(|c| format!("class {}", String::from_utf8_lossy(&c.name))),
        )
        .collect();
    println!("[order:{label}] old unit table:\n  {}", old.join("\n  "));
    println!("[order:{label}] records:\n  {}", new.join("\n  "));
    println!(
        "[order:{label}] closure_starts={:?} anon_class_starts={:?}",
        rec.closure_starts, rec.anon_class_starts
    );
}

#[test]
fn oracle_record_order_probe() {
    // Nested functions: post-order (the nested one lands before its
    // enclosing one, decl.rs's add happens after compile_body).
    order_probe(
        "nested",
        r#"<?php
function f() { function g() {} }
"#,
    );
    // Method-body declarations: the order discrepancy the harness header
    // flags. A named class may NOT be declared inside a method (C's
    // `CG(active_class_entry)` check, zend_compile.c:10031), so this uses the
    // shapes that are legal there: a nested fn and an anon class.
    order_probe(
        "method",
        r#"<?php
class K {
    public function r() {
        function q() {}
        return new class {};
    }
}
"#,
    );
    // A top-level anon class plus a closure in statement position.
    order_probe(
        "anon",
        r#"<?php
$a = new class {};
$f = function () {};
"#,
    );
    // A file-level class with a method containing a closure, plus a
    // top-level function after it.
    order_probe(
        "mixed",
        r#"<?php
class K {
    public function r() {
        return function () {};
    }
}
function tail() {}
"#,
    );
}

// -- Stage 3b: `decl_builder::build_decls` + `build_unit_from_decls` oracle --

/// Runs `decl_builder` on `src`'s C-ops record and asserts order-sensitive
/// parity against the old compiler's `CompiledUnit` (no sorting of tables,
/// own-table `Rc::ptr_eq` identity, hoisted lists, `const_attributes`
/// content, `ClassDecl` method/hook own tables, `localize_decls` round-trip,
/// and cycle-free `Rc` drop).
fn assert_builder_oracle(src: &str, check_table_order_against_old: bool) {
    let (program, old_unit, rec, mut method_oas) = oracle_full(src);
    let opts = CompileOptions {
        filename: "t.php".into(),
        ..CompileOptions::default()
    };
    let built =
        crate::decl_builder::build_decls(&program, Rc::from(src.as_bytes()), opts, &rec, None)
            .expect("decl_builder::build_decls succeeds");
    let main = crate::decl_builder::build_main_host(
        built.table.clone(),
        ZStr::from("t.php"),
        false,
        built.main_num_statics,
    );
    let new_unit = crate::decl_builder::build_unit_from_decls(built, main, old_unit.anon_end);

    assert!(
        Rc::ptr_eq(&new_unit.main.code.decls, &new_unit.decls),
        "main host's code.decls must be the unit table"
    );

    // 1. Unit table follows record order exactly (no sort).
    {
        let nf = new_unit.decls.functions.borrow();
        let nc = new_unit.decls.classes.borrow();
        assert_eq!(nf.len(), rec.functions.len());
        assert_eq!(nc.len(), rec.classes.len());
        for (i, (f, r)) in nf.iter().zip(&rec.functions).enumerate() {
            assert_eq!(
                f.name.as_bytes(),
                crate::decl_builder::host_name(r),
                "fn[{i}] name must match record order"
            );
            assert_eq!(f.line_start, r.line, "fn[{i}] line_start");
        }
        for (i, (c, r)) in nc.iter().zip(&rec.classes).enumerate() {
            assert_eq!(
                c.name.as_bytes(),
                r.name.as_slice(),
                "class[{i}] name must match record order"
            );
            assert_eq!(c.line_start, r.line, "class[{i}] line_start");
        }
        assert_eq!(
            *new_unit.decls.closure_starts.borrow(),
            rec.closure_starts
                .iter()
                .map(|&(s, i)| (s, u32::try_from(i).expect("closure index fits u32")))
                .collect::<Vec<_>>()
        );
        assert_eq!(
            *new_unit.decls.anon_class_starts.borrow(),
            rec.anon_class_starts
                .iter()
                .map(|&(s, i)| (s, u32::try_from(i).expect("anon class index fits u32")))
                .collect::<Vec<_>>()
        );
    }

    // 2. Compare each function host's metadata against the old unit's host
    //    (in exact order when `check_table_order_against_old`, or matched by
    //    (name, line_start) when method-body records precede class records).
    let old_fns = old_unit.decls.functions.borrow();
    let new_fns = new_unit.decls.functions.borrow();
    assert_eq!(new_fns.len(), old_fns.len(), "function count");
    for (i, nf) in new_fns.iter().enumerate() {
        let of = if check_table_order_against_old {
            &old_fns[i]
        } else {
            old_fns
                .iter()
                .find(|o| o.name == nf.name && o.line_start == nf.line_start)
                .unwrap_or_else(|| {
                    panic!(
                        "no old fn matching {} at line {}",
                        String::from_utf8_lossy(nf.name.as_bytes()),
                        nf.line_start
                    )
                })
        };
        assert_eq!(nf.name, of.name, "fn name");
        assert_eq!(
            nf.flags,
            of.flags,
            "fn flags for {}",
            nf.name.to_string_lossy()
        );
        assert_eq!(nf.required, of.required, "fn required");
        assert_eq!(nf.line_start, of.line_start, "fn line_start");
        assert_eq!(nf.line_end, of.line_end, "fn line_end");
        assert_eq!(nf.doc_comment, of.doc_comment, "fn doc_comment");
        assert_eq!(nf.class_name, of.class_name, "fn class_name");
        assert_eq!(nf.return_type, of.return_type, "fn return_type");
        assert_eq!(nf.params.len(), of.params.len(), "fn param count");
        for (np, op) in nf.params.iter().zip(of.params.iter()) {
            assert_eq!(np.name, op.name);
            assert_eq!(np.by_ref, op.by_ref);
            assert_eq!(np.variadic, op.variadic);
            assert_eq!(np.ty, op.ty);
            assert_eq!(np.has_default, op.has_default);
            assert_eq!(np.default_text, op.default_text);
            assert_eq!(np.sensitive, op.sensitive);
            assert_eq!(np.attributes.len(), op.attributes.len());
        }
        // Closure `uses`: compare name, by_ref, cv, implicit (exclude parent_cv).
        let n_uses: Vec<_> = nf
            .uses
            .iter()
            .map(|u| (u.name.as_bytes(), u.by_ref, u.cv, u.implicit))
            .collect();
        let o_uses: Vec<_> = of
            .uses
            .iter()
            .map(|u| (u.name.as_bytes(), u.by_ref, u.cv, u.implicit))
            .collect();
        assert_eq!(
            n_uses,
            o_uses,
            "closure uses for {}",
            nf.name.to_string_lossy()
        );

        // Own-table Rc::ptr_eq identity + grouping (same direct children as old).
        let own_f = nf.code.decls.functions.borrow();
        let own_c = nf.code.decls.classes.borrow();
        for child_f in own_f.iter() {
            assert!(
                new_fns.iter().any(|u| crate::func::Fun::ptr_eq(u, child_f)),
                "own fn {} must share Rc with unit table",
                child_f.name.to_string_lossy()
            );
        }
        for child_c in own_c.iter() {
            assert!(
                new_unit
                    .decls
                    .classes
                    .borrow()
                    .iter()
                    .any(|u| Rc::ptr_eq(u, child_c)),
                "own class {} must share Rc with unit table",
                child_c.name.to_string_lossy()
            );
        }
        let old_own_f: Vec<_> = of
            .code
            .decls
            .functions
            .borrow()
            .iter()
            .map(|f| (f.name.clone(), f.line_start))
            .collect();
        let new_own_f: Vec<_> = own_f
            .iter()
            .map(|f| (f.name.clone(), f.line_start))
            .collect();
        assert_eq!(
            new_own_f,
            old_own_f,
            "own-table direct fn children differ for {}",
            nf.name.to_string_lossy()
        );
        let old_own_c: Vec<_> = of
            .code
            .decls
            .classes
            .borrow()
            .iter()
            .map(|c| (c.name.clone(), c.line_start))
            .collect();
        let new_own_c: Vec<_> = own_c
            .iter()
            .map(|c| (c.name.clone(), c.line_start))
            .collect();
        assert_eq!(
            new_own_c,
            old_own_c,
            "own-table direct class children differ for {}",
            nf.name.to_string_lossy()
        );
    }

    // 3. Compare ClassDecls (metadata + method/hook own-table ptr identity &
    //    direct children).
    let old_cls = old_unit.decls.classes.borrow();
    let new_cls = new_unit.decls.classes.borrow();
    assert_eq!(new_cls.len(), old_cls.len(), "class count");
    for (i, nc) in new_cls.iter().enumerate() {
        let oc = if check_table_order_against_old {
            &old_cls[i]
        } else {
            old_cls
                .iter()
                .find(|o| o.name == nc.name && o.line_start == nc.line_start)
                .unwrap_or_else(|| {
                    panic!(
                        "no old class matching {} at line {}",
                        String::from_utf8_lossy(nc.name.as_bytes()),
                        nc.line_start
                    )
                })
        };
        assert_eq!(nc.name, oc.name);
        assert_eq!(nc.kind, oc.kind);
        assert_eq!(
            nc.flags,
            oc.flags,
            "class flags for {}",
            nc.name.to_string_lossy()
        );
        assert_eq!(nc.parent, oc.parent);
        assert_eq!(nc.interfaces, oc.interfaces);
        assert_eq!(nc.traits, oc.traits);
        assert_eq!(nc.line_start, oc.line_start);
        assert_eq!(nc.line_end, oc.line_end);
        assert_eq!(nc.methods.len(), oc.methods.len());
        for (nm, om) in nc.methods.iter().zip(&oc.methods) {
            assert_eq!(nm.name, om.name);
            assert_eq!(nm.flags, om.flags);
            let nf_own = nm.func.code.decls.functions.borrow();
            let nc_own = nm.func.code.decls.classes.borrow();
            for cf in nf_own.iter() {
                assert!(
                    new_fns.iter().any(|u| crate::func::Fun::ptr_eq(u, cf)),
                    "method {}::{} own fn must share Rc with unit table",
                    nc.name.to_string_lossy(),
                    nm.name.to_string_lossy()
                );
            }
            for cc in nc_own.iter() {
                assert!(
                    new_cls.iter().any(|u| Rc::ptr_eq(u, cc)),
                    "method {}::{} own class must share Rc with unit table",
                    nc.name.to_string_lossy(),
                    nm.name.to_string_lossy()
                );
            }
            let old_mf: Vec<_> = om
                .func
                .code
                .decls
                .functions
                .borrow()
                .iter()
                .map(|f| (f.name.clone(), f.line_start))
                .collect();
            let new_mf: Vec<_> = nf_own
                .iter()
                .map(|f| (f.name.clone(), f.line_start))
                .collect();
            assert_eq!(
                new_mf,
                old_mf,
                "method {}::{} own fns differ",
                nc.name.to_string_lossy(),
                nm.name.to_string_lossy()
            );
            let old_mc: Vec<_> = om
                .func
                .code
                .decls
                .classes
                .borrow()
                .iter()
                .map(|c| (c.name.clone(), c.line_start))
                .collect();
            let new_mc: Vec<_> = nc_own
                .iter()
                .map(|c| (c.name.clone(), c.line_start))
                .collect();
            assert_eq!(
                new_mc,
                old_mc,
                "method {}::{} own classes differ",
                nc.name.to_string_lossy(),
                nm.name.to_string_lossy()
            );
        }
        assert_eq!(nc.props.len(), oc.props.len());
        for (np, op) in nc.props.iter().zip(&oc.props) {
            assert_eq!(np.name, op.name);
            assert_eq!(np.hooks.is_some(), op.hooks.is_some());
            if let (Some(nh), Some(oh)) = (&np.hooks, &op.hooks) {
                for (label, n_opt, o_opt) in [("get", &nh.get, &oh.get), ("set", &nh.set, &oh.set)]
                {
                    assert_eq!(n_opt.is_some(), o_opt.is_some());
                    if let (Some(nf), Some(of)) = (n_opt, o_opt) {
                        let nf_own = nf.code.decls.functions.borrow();
                        let nc_own = nf.code.decls.classes.borrow();
                        for cf in nf_own.iter() {
                            assert!(
                                new_fns.iter().any(|u| crate::func::Fun::ptr_eq(u, cf)),
                                "hook {}::${}::{} own fn must share Rc with unit table",
                                nc.name.to_string_lossy(),
                                np.name.to_string_lossy(),
                                label
                            );
                        }
                        for cc in nc_own.iter() {
                            assert!(
                                new_cls.iter().any(|u| Rc::ptr_eq(u, cc)),
                                "hook {}::${}::{} own class must share Rc with unit table",
                                nc.name.to_string_lossy(),
                                np.name.to_string_lossy(),
                                label
                            );
                        }
                        let old_hf: Vec<_> = of
                            .code
                            .decls
                            .functions
                            .borrow()
                            .iter()
                            .map(|f| (f.name.clone(), f.line_start))
                            .collect();
                        let new_hf: Vec<_> = nf_own
                            .iter()
                            .map(|f| (f.name.clone(), f.line_start))
                            .collect();
                        assert_eq!(new_hf, old_hf, "hook own fns differ");
                        let old_hc: Vec<_> = of
                            .code
                            .decls
                            .classes
                            .borrow()
                            .iter()
                            .map(|c| (c.name.clone(), c.line_start))
                            .collect();
                        let new_hc: Vec<_> = nc_own
                            .iter()
                            .map(|c| (c.name.clone(), c.line_start))
                            .collect();
                        assert_eq!(new_hc, old_hc, "hook own classes differ");
                    }
                }
            }
        }
    }

    // 4. Hoisted lists (by name when table order differs, exact index match
    //    when order matches).
    let old_hf_names: Vec<_> = old_unit
        .hoisted_functions
        .iter()
        .map(|&i| old_fns[i as usize].name.clone())
        .collect();
    let new_hf_names: Vec<_> = new_unit
        .hoisted_functions
        .iter()
        .map(|&i| new_fns[i as usize].name.clone())
        .collect();
    assert_eq!(new_hf_names, old_hf_names, "hoisted_functions differ");
    let old_hc_names: Vec<_> = old_unit
        .hoisted_classes
        .iter()
        .map(|&i| old_cls[i as usize].name.clone())
        .collect();
    let new_hc_names: Vec<_> = new_unit
        .hoisted_classes
        .iter()
        .map(|&i| new_cls[i as usize].name.clone())
        .collect();
    assert_eq!(new_hc_names, old_hc_names, "hoisted_classes differ");
    if check_table_order_against_old {
        assert_eq!(new_unit.hoisted_functions, old_unit.hoisted_functions);
        assert_eq!(new_unit.hoisted_classes, old_unit.hoisted_classes);
    }

    // 5. `const_attributes`: exact count AND resolved attribute content.
    let old_ca = old_unit.decls.const_attributes.borrow();
    let new_ca = new_unit.decls.const_attributes.borrow();
    assert_eq!(new_ca.len(), old_ca.len(), "const_attributes count");
    for (n_list, o_list) in new_ca.iter().zip(old_ca.iter()) {
        assert_eq!(n_list.len(), o_list.len());
        for (na, oa) in n_list.iter().zip(o_list.iter()) {
            assert_eq!(na.name, oa.name, "const attribute resolved name");
            assert_eq!(na.args.len(), oa.args.len(), "const attribute arg count");
            let n_keys: Vec<_> = na.args.iter().map(|(k, _)| k.clone()).collect();
            let o_keys: Vec<_> = oa.args.iter().map(|(k, _)| k.clone()).collect();
            assert_eq!(n_keys, o_keys, "const attribute arg names");
            assert_eq!(na.line, oa.line, "const attribute line");
            assert_eq!(na.strict, oa.strict, "const attribute strict");
        }
    }

    // 6. `localize_decls` round-trip on every compiled method/hook op array
    //    against the new unit's DeclTable and each host's own table.
    //    (Note: `method_oas` emitted ops indexing `old_unit.decls`; when table
    //    order matches, `localize_decls` against `new_unit.decls` works
    //    directly for all ops including DECLARE_FUNCTION/LAMBDA/CLASS/ANON.)
    if check_table_order_against_old {
        for (cls_name, m_name, oa) in &mut method_oas {
            let Some(cls) = new_cls
                .iter()
                .find(|c| c.name.as_bytes() == cls_name.as_slice())
            else {
                continue;
            };
            let own = if let Some(m) = cls
                .methods
                .iter()
                .find(|m| m.name.as_bytes().eq_ignore_ascii_case(m_name))
            {
                m.func.code.decls.clone()
            } else if let Some(rest) = m_name.strip_prefix(b"$") {
                let mut parts = rest.splitn(2, |&b| b == b':');
                let pname = parts.next().unwrap_or_default();
                let kind = parts
                    .next()
                    .and_then(|s| s.strip_prefix(b":"))
                    .unwrap_or_default();
                let Some(p) = cls.props.iter().find(|p| p.name.as_bytes() == pname) else {
                    continue;
                };
                let Some(ph) = p.hooks.as_ref() else { continue };
                let Some(h) = (if kind.eq_ignore_ascii_case(b"set") {
                    &ph.set
                } else {
                    &ph.get
                })
                .as_ref() else {
                    continue;
                };
                h.code.decls.clone()
            } else {
                continue;
            };
            assert!(
                crate::zend_execute::localize_decls(oa, &new_unit.decls, &own).is_some(),
                "localize_decls failed for {}::{}",
                String::from_utf8_lossy(cls_name),
                String::from_utf8_lossy(m_name)
            );
        }
    }

    // 7. Ownership / cycle-free drop: downgrade unit table, every host, and
    //    every class; drop the unit; verify zero leaked Rcs.
    let weak_table = Rc::downgrade(&new_unit.decls);
    let weak_fns: Vec<_> = new_fns.iter().map(crate::func::Fun::downgrade).collect();
    let weak_cls: Vec<_> = new_cls.iter().map(Rc::downgrade).collect();
    drop(old_fns);
    drop(new_fns);
    drop(old_cls);
    drop(new_cls);
    drop(old_ca);
    drop(new_ca);
    drop(method_oas);
    drop(new_unit);
    assert!(
        weak_table.upgrade().is_none(),
        "unit DeclTable leaked after drop (Rc cycle)"
    );
    for (i, w) in weak_fns.iter().enumerate() {
        assert!(w.upgrade().is_none(), "fn[{i}] leaked after drop");
    }
    for (i, w) in weak_cls.iter().enumerate() {
        assert!(w.upgrade().is_none(), "class[{i}] leaked after drop");
    }
}

#[test]
fn builder_oracle_functions_closures_and_nesting() {
    assert_builder_oracle(
        r#"<?php
/** doc */
function Alpha(int $x, string $y = 'hi'): int { return $x; }
if (Alpha(1)) { $y = 1; }
function Beta() { return 1; }
{
    function InBlock() { return 2; }
}
function Outer() {
    function Inner() {
        function GrandChild() { return 9; }
        return GrandChild();
    }
    $c = static function ($a) use (&$x) { return fn($b) => $a + $b; };
    return Inner();
}
$g = 1;
$f = function ($x) use ($g) { return $x + $g; };
$h = fn($z) => $z * 2;
"#,
        true,
    );
}

#[test]
fn builder_oracle_classes_namespaces_and_const_attributes() {
    assert_builder_oracle(
        r#"<?php
namespace App\Sub {
    use Foo\Bar as MyAttr;
    use Baz\{Qux, Quux as AliasParent};

    #[MyAttr(1, 'two')]
    const C1 = 42;

    #[Qux]
    const C2 = 'ok';

    class Base {
        public const K = 1;
        public function m(): int { return self::K; }
    }
    class Child extends Base {
        public function m(): int { return parent::m(); }
    }
    interface Iface {
        public function im();
    }
    trait Tr {
        public function tm() { return 5; }
    }
    class UsesT {
        use Tr;
    }
    enum Color: string {
        case Red = 'r';
    }
    if (true) {
        class Cond {
            public static function s() { return 6; }
        }
    }
    $a = new class extends Base {
        public function y() { return 2; }
    };
    $b = new class {
        public function z() { return 3; }
    };
}
"#,
        true,
    );
}

#[test]
fn builder_oracle_method_nested_fn_closure_and_anon_class() {
    assert_builder_oracle(
        r#"<?php
class K {
    public function r() {
        function q() {
            return fn($v) => $v + 1;
        }
        $x = 1;
        $c = function () use ($x) { return $x; };
        return new class {
            public function inner() { return 42; }
        };
    }
}
function tail() {
    class InsideFn {
        public function m() { return fn() => 1; }
    }
    return new InsideFn();
}
"#,
        false,
    );
}

#[test]
fn builder_oracle_property_hooks_and_promoted_hooks() {
    assert_builder_oracle(
        r#"<?php
class Hooked {
    private string $backing = 'a';
    public string $name {
        get {
            $f = fn() => $this->backing;
            return $f();
        }
        set(string $v) {
            $g = function () use ($v) { return $v; };
            $this->backing = $g();
        }
    }
    public function __construct(
        public int $count {
            get => (fn() => $this->count)();
            set(int $v) {
                $obj = new class($v) {
                    public function __construct(public int $n) {}
                };
                $this->count = $obj->n;
            }
        }
    ) {}
}
"#,
        true,
    );
}

#[test]
fn builder_oracle_multiple_namespaces_and_nested_anon_classes() {
    assert_builder_oracle(
        r#"<?php
namespace First {
    use Ext\Attr as A1;
    #[A1]
    const X = 1;
    function f1() {
        return new class {
            public function make() {
                return new class {
                    public function leaf() { return fn($z) => $z; }
                };
            }
        };
    }
}
namespace Second {
    use Other\Attr as A2;
    #[A2('k')]
    const Y = 2;
    class C2 {}
}
"#,
        false,
    );
}

#[test]
fn builder_rejects_attributes_on_multiple_constants() {
    let src = "<?php\n#[Attr]\nconst A = 1, B = 2;\n";
    let program =
        php_parser::parse(src.as_bytes(), &php_parser::ParseOptions::default()).expect("parses");
    let rec = DeclRecorder {
        const_attributes: vec![Vec::new()],
        ..DeclRecorder::default()
    };
    let opts = CompileOptions {
        filename: "t.php".into(),
        ..CompileOptions::default()
    };
    let err =
        crate::decl_builder::build_decls(&program, Rc::from(src.as_bytes()), opts, &rec, None)
            .err()
            .expect("multi-const attribute must fail");
    assert!(
        err.message
            .contains("Cannot apply attributes to multiple constants at once"),
        "{}",
        err.message
    );
    assert_eq!(err.line, 3);
}

// -- Stage 4a: Standalone C-ops pass (ZERO old compiler!) + decl_builder --

/// Compiles `src` purely through the C-ops pass with NO pre-existing old unit
/// (`closure_decl = None`, `func_decl = None`, `class_decl = None`,
/// `anon_class = None`, `early_bound = None`), builds the `CompiledUnit` via
/// `decl_builder`, attaches all op arrays (`attach_unit_op_arrays` + methods
/// + property hooks with `localize_decls`), and compares against the old
/// compiler's `CompiledUnit`.
fn assert_standalone_c_ops_oracle(src: &str) {
    let program =
        php_parser::parse(src.as_bytes(), &php_parser::ParseOptions::default()).expect("parses");
    let opts = CompileOptions {
        filename: "t.php".into(),
        ..CompileOptions::default()
    };
    let old_unit =
        compiler::compile(&program, Rc::from(src.as_bytes()), opts.clone()).expect("old compiler");

    // Standalone C-ops pass: NO lookups from `old_unit`!
    let mut env = ZendCompile::env(None, None, Some(ZStr::from("t.php")), None, None, None);
    env.anon_base = 0;
    env.anon_next = 0;

    let mut method_oas: Vec<(
        Vec<u8>,
        Option<u32>,
        Vec<u8>,
        Box<crate::zend_execute::OpArray>,
        Vec<(ZStr, Box<crate::zend_execute::OpArray>)>,
    )> = Vec::new();
    let mut fenv = env.method_env();
    fenv.declared = std::rc::Rc::new(file_functions(&program.statements));
    let anon = file_anon_classes(&program.statements);
    let mut classes: Vec<(php_parser::ast::ClassDecl, NsCtx, Option<u32>)> = Vec::new();
    let known: Vec<usize> = file_classes(&program.statements)
        .iter()
        .filter_map(|(st, ..)| match &st.kind {
            php_parser::ast::StmtKind::Class(d) => {
                Some(std::ptr::from_ref::<php_parser::ast::ClassDecl>(&**d) as usize)
            }
            _ => None,
        })
        .collect();
    for (st, ns, _top) in file_classes(&program.statements) {
        if let php_parser::ast::StmtKind::Class(d) = &st.kind {
            classes.push(((**d).clone(), ns, None));
        }
    }
    for (d, ns) in file_inner_classes(&program.statements, &known) {
        classes.push((d, ns, None));
    }
    for (d, ns) in anon {
        let start = d.span.start;
        classes.push((d, ns, Some(start)));
    }
    for (d, ns, anon_start) in classes {
        let is_trait = d.kind == php_parser::ast::ClassKind::Trait;
        let full = if anon_start.is_some() {
            // Standalone method pass doesn't need the final anon counter yet
            // for method compilation; we match anon classes by `anon_start`!
            b"class@anonymous".to_vec()
        } else {
            let Some(name) = d.name.as_ref() else {
                continue;
            };
            ns.prefix_with_ns(&name.name)
        };
        let lc = full.to_ascii_lowercase();
        let mut menv = fenv.method_env();
        menv.ns = ns;
        menv.class_name = Some(ZStr::from(full.clone()));
        menv.in_trait = is_trait;
        menv.ticks = file_ticks_at(&program.statements, d.span.start);
        let class_methods = ClassMethods::default();
        menv.class_methods = class_methods.clone();
        let class_consts = ClassConsts::default();
        menv.class_consts = class_consts.clone();
        let mut hooked: Vec<(
            &[u8],
            Option<&php_parser::ast::Type>,
            &[php_parser::ast::PropertyHook],
        )> = Vec::new();
        for m in &d.members {
            match &m.kind {
                php_parser::ast::ClassMemberKind::Const(_) if is_trait => continue,
                php_parser::ast::ClassMemberKind::Const(g) => {
                    let deprecated = menv.has_deprecated_attribute(&g.attributes);
                    for c in &g.consts {
                        let value = menv.class_const_value(&c.value, g.ty.as_ref());
                        class_consts.borrow_mut().push(ClassConstCt {
                            name: c.name.name.to_vec(),
                            value,
                            deprecated,
                        });
                    }
                    continue;
                }
                php_parser::ast::ClassMemberKind::EnumCase(ec) => {
                    class_consts.borrow_mut().push(ClassConstCt {
                        name: ec.name.name.to_vec(),
                        value: None,
                        deprecated: false,
                    });
                    continue;
                }
                php_parser::ast::ClassMemberKind::Property(pg) => {
                    for p in &pg.props {
                        if let Some(h) = &p.hooks {
                            hooked.push((&p.name.name[..], pg.ty.as_ref(), h));
                        }
                    }
                    continue;
                }
                _ => {}
            }
            let php_parser::ast::ClassMemberKind::Method(md) = &m.kind else {
                continue;
            };
            for p in &md.params {
                if let Some(h) = &p.hooks {
                    hooked.push((&p.name.name[..], p.ty.as_ref(), h));
                }
            }
            let call_notice = menv.has_call_attribute(&md.attributes);
            class_methods.borrow_mut().push(ClassMethod {
                lc: md.name.name.to_ascii_lowercase(),
                bound: md.modifiers.intersects(
                    php_parser::ast::Modifiers::PRIVATE | php_parser::ast::Modifiers::FINAL,
                ),
                ref_params: (
                    md.params.iter().map(|p| p.by_ref).collect(),
                    md.params.last().is_some_and(|p| p.variadic),
                ),
                names: crate::zend_compile::param_names(&md.params),
                on_zend: !call_notice,
            });
            if md.body.is_none() {
                continue;
            }
            let (fn_base, cls_base) = fenv.record_counts();
            menv.fn_idx_base = fn_base;
            menv.class_idx_base = cls_base;
            reset_unsupported();
            let mut mc = menv.compile_method(&lc, md).unwrap_or_else(|_| {
                panic!(
                    "standalone method {}::{} failed",
                    String::from_utf8_lossy(&full),
                    md.name.as_str_lossy()
                )
            });
            fenv.merge_record(mc.take_record());
            menv.anon_next = mc.anon_next;
            let mut nested = Vec::new();
            let oa = crate::zend_execute::build_op_array(mc, &ZStr::from("t.php"), &mut nested)
                .expect("build_op_array method");
            method_oas.push((full.clone(), anon_start, md.name.name.to_vec(), oa, nested));
        }
        for (pname, ty, hooks) in hooked {
            for h in hooks {
                let Some(md) = hook_as_method(pname, ty, h) else {
                    continue;
                };
                let (fn_base, cls_base) = fenv.record_counts();
                menv.fn_idx_base = fn_base;
                menv.class_idx_base = cls_base;
                reset_unsupported();
                let mut mc = menv.compile_method(&lc, &md).unwrap_or_else(|_| {
                    panic!(
                        "standalone hook {}::{} failed",
                        String::from_utf8_lossy(&full),
                        md.name.as_str_lossy()
                    )
                });
                fenv.merge_record(mc.take_record());
                menv.anon_next = mc.anon_next;
                let mut nested = Vec::new();
                let oa = crate::zend_execute::build_op_array(mc, &ZStr::from("t.php"), &mut nested)
                    .expect("build_op_array hook");
                method_oas.push((full.clone(), anon_start, md.name.name.to_vec(), oa, nested));
            }
        }
        fenv.anon_next = menv.anon_next;
    }
    env.merge_record(fenv.take_record());
    env.anon_next = fenv.anon_next;

    let mut c = ZendCompile::compile_script_env(&program.statements, env)
        .expect("standalone C-ops compile_script_env succeeds");
    let rec = c.take_record();
    let anon_end = c.anon_next;

    // Build CompiledUnit purely from C-ops record + AST!
    let built =
        crate::decl_builder::build_decls(&program, Rc::from(src.as_bytes()), opts, &rec, None)
            .expect("decl_builder::build_decls succeeds");
    let main = crate::decl_builder::build_main_host(
        built.table.clone(),
        ZStr::from("t.php"),
        false,
        built.main_num_statics,
    );
    let new_unit = crate::decl_builder::build_unit_from_decls(built, main, anon_end);

    // Attach main + top-level/nested/closure op arrays (runs `localize_decls` on all of them!).
    assert!(
        crate::zend_execute::attach_unit_op_arrays(c, &ZStr::from("t.php"), &new_unit).is_some(),
        "attach_unit_op_arrays must succeed on standalone CompiledUnit"
    );
    assert!(new_unit.main.code.zend.is_set(), "main op array attached");

    // Attach method + hook op arrays and their nested closures via `localize_decls`!
    {
        let new_cls = new_unit.decls.classes.borrow();
        let anon_starts = new_unit.decls.anon_class_starts.borrow();
        for (cls_name, anon_start, m_name, mut oa, nested) in method_oas {
            for (key, f) in nested {
                if let Some(idx) = closure_key_index(&key) {
                    crate::zend_execute::attach_closure_body(Some(&new_unit.decls), idx, f);
                }
            }
            let cls = if let Some(start) = anon_start {
                let idx = anon_starts
                    .iter()
                    .find(|(s, _)| *s == start)
                    .map(|(_, i)| *i as usize)
                    .expect("anon class start found");
                &new_cls[idx]
            } else {
                new_cls
                    .iter()
                    .find(|c| c.name.as_bytes() == cls_name.as_slice())
                    .expect("named class found")
            };
            let host = if let Some(m) = cls
                .methods
                .iter()
                .find(|m| m.name.as_bytes().eq_ignore_ascii_case(&m_name))
            {
                &m.func
            } else {
                let rest = m_name.strip_prefix(b"$").expect("hook name");
                let mut parts = rest.splitn(2, |&b| b == b':');
                let pname = parts.next().unwrap_or_default();
                let kind = parts
                    .next()
                    .and_then(|s| s.strip_prefix(b":"))
                    .unwrap_or_default();
                let p = cls
                    .props
                    .iter()
                    .find(|p| p.name.as_bytes() == pname)
                    .expect("hooked prop");
                let ph = p.hooks.as_ref().expect("hooks");
                if kind.eq_ignore_ascii_case(b"set") {
                    ph.set.as_ref().expect("set hook")
                } else {
                    ph.get.as_ref().expect("get hook")
                }
            };
            assert!(
                crate::zend_execute::localize_decls(&mut oa, &new_unit.decls, &host.code.decls)
                    .is_some(),
                "standalone localize_decls failed for {}::{}",
                String::from_utf8_lossy(&cls_name),
                String::from_utf8_lossy(&m_name)
            );
            let _ = host.code.zend.set(oa);
        }
    }

    // Verify EVERY function host in the unit table got its Zend OpArray attached!
    for (i, f) in new_unit.decls.functions.borrow().iter().enumerate() {
        assert!(
            f.code.zend.is_set(),
            "fn[{i}] ({}) missing attached Zend OpArray",
            f.name.to_string_lossy()
        );
    }

    // Compare declaration sets & hoisted sets against the old compiler.
    assert_eq!(
        new_unit.decls.functions.borrow().len(),
        old_unit.decls.functions.borrow().len(),
        "function count"
    );
    assert_eq!(
        new_unit.decls.classes.borrow().len(),
        old_unit.decls.classes.borrow().len(),
        "class count"
    );
    let old_hf: Vec<_> = old_unit
        .hoisted_functions
        .iter()
        .map(|&i| old_unit.decls.functions.borrow()[i as usize].name.clone())
        .collect();
    let new_hf: Vec<_> = new_unit
        .hoisted_functions
        .iter()
        .map(|&i| new_unit.decls.functions.borrow()[i as usize].name.clone())
        .collect();
    assert_eq!(new_hf, old_hf, "hoisted_functions");
    let old_hc: Vec<_> = old_unit
        .hoisted_classes
        .iter()
        .map(|&i| old_unit.decls.classes.borrow()[i as usize].name.clone())
        .collect();
    let new_hc: Vec<_> = new_unit
        .hoisted_classes
        .iter()
        .map(|&i| new_unit.decls.classes.borrow()[i as usize].name.clone())
        .collect();
    assert_eq!(new_hc, old_hc, "hoisted_classes");
    assert_eq!(
        new_unit.decls.const_attributes.borrow().len(),
        old_unit.decls.const_attributes.borrow().len(),
        "const_attributes count"
    );
}

#[test]
fn standalone_c_ops_produces_full_attached_unit_without_old_compiler() {
    assert_standalone_c_ops_oracle(
        r#"<?php
namespace App {
    use Ext\Tag;

    #[Tag(1)]
    const VER = 1;

    function outer(int $x) {
        function inner($y) { return $y + 1; }
        $a = 10;
        $arrow = fn($z) => $x + $a + $z;
        $nested_arrow = fn($p) => fn($q) => $a + $p + $q;
        $cl = function ($u) use ($a, &$x) {
            return fn($v) => $u + $a + $v;
        };
        return $arrow(inner(1));
    }

    class Base {
        public function m() {
            function in_method() { return 7; }
            $k = 2;
            $c = function () use ($k) { return $k; };
            return new class($k) {
                public function __construct(public int $v) {}
                public function getV() { return fn() => $this->v; }
            };
        }
    }

    class Child extends Base {}

    trait Tr { public function t() { return 1; } }
    class UsesT { use Tr; }

    class WithHooks {
        private int $v = 0;
        public int $prop {
            get => (fn() => $this->v)();
            set(int $x) {
                $f = function () use ($x) { return $x; };
                $this->v = $f();
            }
        }
    }

    if (true) {
        class Cond {
            public function f() { return 3; }
        }
    }
}
"#,
    );
}

#[test]
fn standalone_c_ops_frameless_ns_call_does_not_duplicate_lambda_record() {
    assert_standalone_c_ops_oracle(
        r#"<?php
namespace N;
class A {
    public static function f() {
        return match (true) {
            isset($_ENV['X']) => 1,
            default => dirname(array_values(array_filter([1], fn ($p) => $p))[0]),
        };
    }
}
"#,
    );
}
