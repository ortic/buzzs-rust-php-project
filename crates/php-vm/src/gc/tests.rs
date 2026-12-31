// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Script-level tests of the cycle collector (expected output from
//! `/usr/bin/php8.5 -n`, or php-src master where the two differ).

use crate::{Vm, VmOptions};
use php_runtime::ref_roots::{self, Root};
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

fn run(src: &str) -> String {
    let sink = Sink::default();
    let mut vm = Vm::new(&VmOptions::default(), Box::new(sink.clone()));
    vm.run_script(src.as_bytes(), "t.php");
    drop(vm);
    let out = sink.0.borrow().clone();
    String::from_utf8_lossy(&out).into_owned()
}

#[test]
fn object_self_cycle() {
    let out = run("<?php $a = new stdClass; $a->a = $a; unset($a); var_dump(gc_collect_cycles());");
    assert_eq!(out, "int(1)\n");
}

#[test]
fn live_cycle_is_kept() {
    let out = run(
        "<?php $a = new stdClass; $a->a = $a; var_dump(gc_collect_cycles()); var_dump($a->a === $a);",
    );
    assert_eq!(out, "int(0)\nbool(true)\n");
}

#[test]
fn object_array_cycle_counts_both() {
    let out = run(
        "<?php $a = new stdClass; $a->x = [1]; $a->x[] = $a; unset($a); var_dump(gc_collect_cycles());",
    );
    assert_eq!(out, "int(2)\n");
}

#[test]
fn two_object_cycle_with_destructors() {
    let out = run(
        "<?php class F { public $o; public $n; function __construct($n) { $this->n = $n; }\n\
         function __destruct() { echo \"d{$this->n}\\n\"; } }\n\
         $a = new F(1); $b = new F(2); $a->o = $b; $b->o = $a; unset($a, $b);\n\
         var_dump(gc_collect_cycles()); echo \"end\\n\";",
    );
    assert_eq!(out, "d1\nd2\nint(2)\nend\n");
}

#[test]
fn destructor_resurrection() {
    let out = run(
        "<?php class R { public $self; function __destruct() { $GLOBALS['keep'] = $this; } }\n\
         $r = new R; $r->self = $r; unset($r);\n\
         var_dump(gc_collect_cycles()); var_dump($keep->self === $keep);",
    );
    assert_eq!(out, "int(0)\nbool(true)\n");
}

#[test]
fn closure_cycle() {
    let out = run(
        "<?php class C { public $f; function __construct() { $this->f = function () { return $this; }; } }\n\
         $c = new C; unset($c); var_dump(gc_collect_cycles());",
    );
    assert_eq!(out, "int(2)\n");
}

#[test]
fn closure_use_by_reference_cycle() {
    let out = run(
        "<?php function f() { $fn = function () use (&$fn) {}; } f(); var_dump(gc_collect_cycles());",
    );
    assert_eq!(out, "int(1)\n");
}

#[test]
fn generator_cycle() {
    let out = run("<?php function g($o) { yield 1; }\n\
         $o = new stdClass; $o->g = g($o); $o->g->current(); unset($o);\n\
         var_dump(gc_collect_cycles());");
    // The generator has a destructor (`dtor_obj`): it is freed by the
    // re-run, the stdClass in the first pass is excluded as nested data.
    assert_eq!(out, "int(1)\n");
}

#[test]
fn weakref_cleared_by_collection() {
    let out = run(
        "<?php $o = new stdClass; $o->o = $o; $w = WeakReference::create($o); unset($o);\n\
         var_dump($w->get() !== null); gc_collect_cycles(); var_dump($w->get());",
    );
    assert_eq!(out, "bool(true)\nNULL\n");
}

#[test]
#[ignore = "needs the WeakMap traversal of gc-proposals (weakref.rs)"]
fn weakmap_entry_does_not_keep_key_alive() {
    let out = run(
        "<?php $m = new WeakMap; $o = new stdClass; $m[$o] = $o; unset($o);\n\
         var_dump($m->count()); var_dump(gc_collect_cycles()); var_dump($m->count());",
    );
    assert_eq!(out, "int(1)\nint(1)\nint(0)\n");
}

#[test]
fn weakmap_value_kept_while_map_and_key_live() {
    let out = run(
        "<?php $m = new WeakMap; $o = new stdClass; $v = new stdClass; $v->v = $v; $m[$o] = $v; unset($v);\n\
         var_dump(gc_collect_cycles()); var_dump($m->count());",
    );
    assert_eq!(out, "int(0)\nint(1)\n");
}

#[test]
fn enable_disable_and_ini() {
    let out = run(
        "<?php gc_disable(); var_dump(gc_enabled(), ini_get('zend.enable_gc'));\n\
         gc_enable(); var_dump(gc_enabled(), ini_get('zend.enable_gc'));\n\
         ini_set('zend.enable_gc', '0'); var_dump(gc_enabled());",
    );
    assert_eq!(
        out,
        "bool(false)\nstring(1) \"0\"\nbool(true)\nstring(1) \"1\"\nbool(false)\n"
    );
}

#[test]
fn status_shape() {
    let out = run(
        "<?php foreach (gc_status() as $k => $_) { echo $k, ','; } echo \"\\n\";\n\
         $o = new stdClass; $o->o = $o; unset($o); gc_collect_cycles(); gc_collect_cycles();\n\
         $s = gc_status(); var_dump($s['runs'], $s['collected'], $s['threshold'], $s['running']);",
    );
    assert_eq!(
        out,
        "running,protected,full,runs,collected,threshold,buffer_size,roots,application_time,collector_time,destructor_time,free_time,\n\
         int(1)\nint(1)\nint(10001)\nbool(false)\n"
    );
}

#[test]
fn nested_collection_returns_zero() {
    let out = run(
        "<?php class N { public $s; function __destruct() { var_dump(gc_status()['running'], gc_collect_cycles()); } }\n\
         $n = new N; $n->s = $n; unset($n); var_dump(gc_collect_cycles());",
    );
    assert_eq!(out, "bool(true)\nint(0)\nint(1)\n");
}

#[test]
fn exceptions_from_destructors_are_chained() {
    let out = run(
        "<?php class E { public $o; function __destruct() { throw new Exception('x'); } }\n\
         $a = new E; $b = new E; $a->o = $b; $b->o = $a; unset($a, $b);\n\
         try { gc_collect_cycles(); } catch (Exception $e) { var_dump($e->getPrevious() instanceof Exception); }",
    );
    assert_eq!(out, "bool(true)\n");
}

#[test]
#[ignore = "needs the php-runtime reference roots of gc-proposals"]
fn reference_array_cycle() {
    let out = run("<?php $a = []; $a[] = &$a; unset($a); var_dump(gc_collect_cycles());");
    assert_eq!(out, "int(1)\n");
}

#[test]
fn destructor_objects_freed_by_rerun() {
    // php-src's gc_017: destructors unlink the nodes; only the root
    // object is left for the re-run.
    let out = run(
        "<?php class N { public $name; public $children; public $parent;\n\
         function __construct($n) { $this->name = $n; }\n\
         function insert($c) { $c->parent = $this; $this->children[] = $c; }\n\
         function __destruct() { echo $this->name; unset($this->name, $this->children, $this->parent); } }\n\
         $a = new N('A'); $b = new N('B'); $c = new N('C'); $a->insert($b); $a->insert($c);\n\
         unset($a, $b, $c); echo ' ', gc_collect_cycles(), \"\\n\";",
    );
    assert_eq!(out, " ABC1\n");
}

#[test]
fn nested_data_of_destructor_object_survives_pass() {
    // php-src's bug69446: the destructor resurrects its object; the cycle
    // holding it is freed, the object and its data are kept.
    let out = run(
        "<?php class Bad { public $x; function __destruct() { $GLOBALS['bar'] = $this; } }\n\
         $foo = new stdClass; $foo->foo = $foo; $foo->bad = new Bad; $foo->bad->x = new stdClass;\n\
         unset($foo); var_dump(gc_collect_cycles()); var_dump($bar->x instanceof stdClass);",
    );
    assert_eq!(out, "int(1)\nbool(true)\n");
}

#[test]
#[ignore = "needs the Fiber traversal of gc-proposals (fiber.rs)"]
fn fiber_callback_cycle() {
    // php-src's fibers/gc-cycle-callback.
    let out = run(
        "<?php $ref = new class { public $fiber; function __destruct() { echo \"DTOR\\n\"; } };\n\
         $fiber = new Fiber(function () use ($ref) {}); $ref->fiber = $fiber;\n\
         $fiber = null; $ref = null; echo \"COLLECT\\n\"; gc_collect_cycles(); echo \"DONE\\n\";",
    );
    assert_eq!(out, "COLLECT\nDTOR\nDONE\n");
}

#[test]
#[ignore = "needs the safe-point and release-site hooks of gc-proposals (exec.rs)"]
fn threshold_triggers_automatic_collection() {
    let out = run(
        "<?php for ($i = 0; $i < 25000; $i++) { $o = new stdClass; $o->self = $o; }\n\
         $s = gc_status(); var_dump($s['runs'] >= 2, $s['collected'] >= 20000);",
    );
    assert_eq!(out, "bool(true)\nbool(true)\n");
}

/// Bug #43450: a buffered root whose handle is freed leaves the buffer
/// (`GC_REMOVE_FROM_BUFFER`), so short-lived objects do not grow it.
#[test]
fn freed_objects_leave_the_root_buffer() {
    let sink = Sink::default();
    let mut vm = Vm::new(&VmOptions::default(), Box::new(sink.clone()));
    vm.run_script(
        b"<?php class Q { function m() {} }\nfor ($i = 0; $i < 1000; $i++) { $q = new Q; $q->m(); }\necho 'ok';",
        "t.php",
    );
    let len = ref_roots::first_unused();
    drop(vm);
    assert_eq!(sink.0.borrow().as_slice(), b"ok");
    assert!(len < 16, "{len} buffered entries");
}

/// Destructors collected inside a fiber run in the collector's own fiber,
/// started by the engine (`zend_fiber_start`): their backtraces continue
/// with `gc_collect_cycles()`, without a `Fiber->start()` frame.
#[test]
fn destructor_fiber_backtrace_continues_with_the_collection() {
    let out = run(
        "<?php class C { public $s; function __construct() { $this->s = $this; }\n\
         function __destruct() { echo (new Exception)->getTraceAsString(), \"\\n\"; } }\n\
         $f = new Fiber(function () {\n\
         new C; gc_collect_cycles();\n\
         });\n\
         $f->start();",
    );
    assert_eq!(
        out,
        "#0 [internal function]: C->__destruct()\n\
         #1 [internal function]: gc_destructor_fiber()\n\
         #2 t.php(4): gc_collect_cycles()\n\
         #3 [internal function]: {closure:t.php:3}()\n\
         #4 t.php(6): Fiber->start()\n\
         #5 {main}\n"
    );
}

/// oss-fuzz-471533782: an abandoned destructor fiber (its destructor
/// suspended it) is destroyed before the next one starts; its unwinding
/// has no caller (`prev_execute_data` is `NULL`), and what it throws is
/// chained to the destructors' exceptions (`remember_prev_exception`).
#[test]
fn abandoned_destructor_fiber_is_destroyed_detached() {
    let out = run(
        "<?php class C { public static $pending; public $s; function __construct() { $this->s = $this; }\n\
         function __destruct() {\n\
         if (self::$pending === null) {\n\
         try { Fiber::suspend(); } finally { self::$pending = new RuntimeException('pending'); throw self::$pending; }\n\
         }\n\
         throw new LogicException('thrown', 0, self::$pending); } }\n\
         $f = new Fiber(function () {\n\
         new C; new C;\n\
         try { gc_collect_cycles(); } catch (Throwable $t) {\n\
         echo $t->getPrevious()->getTraceAsString(), \"\\n\";\n\
         for (; $t !== null; $t = $t->getPrevious()) { echo $t->getMessage(), \"\\n\"; } }\n\
         });\n\
         $f->start();",
    );
    assert_eq!(
        out,
        "#0 [internal function]: C->__destruct()\n\
         #1 [internal function]: gc_destructor_fiber()\n\
         #2 {main}\n\
         thrown\npending\n"
    );
}

/// The collector keeps one destructor fiber (`GC_G(dtor_fiber)`) from the first
/// run inside a fiber to the end of the request, and so the handle of its
/// object: the next object gets the number it gets in php-src. A program with
/// a handle to it finds it suspended, may resume it, and it goes on with the
/// next run; one a destructor suspended is not the collector's any more.
/// Expected from php8.5 -n and master.
#[test]
fn the_destructor_fiber_is_kept() {
    let out = run(r#"<?php
class D { public $a; public static $f = []; public static $s = 0; function __construct(public $n) { $this->a = $this; }
  function __destruct() { $c = Fiber::getCurrent(); self::$f[$this->n] = $c; echo "d{$this->n}", $c ? '#' . spl_object_id($c) : ' main', ' ';
    if ($this->n == 7) echo "trace\n", (new Exception)->getTraceAsString(), "\n"; if ($this->n === self::$s) echo '[got ', Fiber::suspend("s{$this->n}"), '] '; if ($this->n == 9) throw new Exception('nine'); } }
function run(int ...$n) { foreach ($n as $i) new D($i); try { echo '=', gc_collect_cycles(); } catch (Exception $e) { echo $e->getMessage(); }
  $o = new stdClass; echo ' next #', spl_object_id($o), "\n"; }
$main = new Fiber(function () {
  run(1); run(2, 3); $g = D::$f[1]; var_dump($g === D::$f[3], $g->isSuspended());
  var_dump($g->resume('x'), $g->isSuspended()); run(4); var_dump($g === D::$f[4]);
  run(7);
  D::$s = 5; run(5, 6); var_dump($g === D::$f[5], $g === D::$f[6]); $h = D::$f[6]; D::$s = 0;
  var_dump($g->resume('y'), $g->isTerminated()); run(8); var_dump($h === D::$f[8]);
  run(9); run(10); var_dump($h === D::$f[10]); D::$f = []; $g = $h = null; run(11); D::$f = [];
});
$main->start(); $main = null; run(12);
$main = new Fiber(function () { run(13); D::$f = []; Fiber::suspend(); }); $main->start(); echo "end\n";"#);
    let expected = r"=d1#4 1 next #3
=d2#4 d3#4 2 next #5
bool(true)
bool(true)
NULL
bool(true)
=d4#4 1 next #5
bool(true)
=d7#4 trace
#0 [internal function]: D->__destruct()
#1 [internal function]: gc_destructor_fiber()
#2 t.php(5): gc_collect_cycles()
#3 t.php(10): run(7)
#4 [internal function]: {closure:t.php:7}()
#5 t.php(15): Fiber->start()
#6 {main}
1 next #5
=d5#4 [got d6#6 1 next #3
bool(true)
bool(false)
y] NULL
bool(true)
=d8#6 2 next #3
bool(true)
=d9#6 nine next #3
=d10#6 1 next #3
bool(true)
=d11#6 1 next #4
=d12 main 1 next #1
=d13#6 1 next #4
end
";
    assert_eq!(out, expected);
}

/// Every destructor fiber runs the same function: the VM keeps a record of
/// each internal function called ([`Vm::zend_internal_by_ptr`]), and a function
/// for each fiber was one more of them for good, 564 bytes a request.
#[test]
fn destructor_fibers_share_their_function() {
    let sink = Sink::default();
    let mut vm = Vm::new(&VmOptions::default(), Box::new(sink.clone()));
    let mut records = |n: u32| {
        let src = r"<?php
class SN { public $s; function __destruct() { echo Fiber::getCurrent() ? 'f' : '-'; Fiber::suspend(); } }
for ($i = 0; $i < N; $i++) {
    $f = new Fiber(function () { $s = new SN; $s->s = $s; unset($s); gc_collect_cycles(); });
    $f->start(); if ($f->isSuspended()) $f->resume();
}
var_dump(function_exists('gc_destructor_fiber'));";
        vm.run_script(src.replace('N', &n.to_string()).as_bytes(), "t.php");
        vm.zend_internal_by_ptr.len()
    };
    let once = records(1);
    assert_eq!(records(8), once);
    drop(vm);
    let out = String::from_utf8_lossy(&sink.0.borrow()).into_owned();
    assert_eq!(out, "fbool(false)\nffffffffbool(false)\n");
}

/// `[A::class, 'm']` is a compile-time literal (`A::class` folds to a
/// string), so the collector counts only the object and the fiber of a
/// cycle through a fiber's callable.
#[test]
fn class_name_callable_array_is_a_literal() {
    let out = run(
        "<?php class A { public $fiber; function m() {}\n\
         function keep() { $this->fiber = new Fiber([A::class, 'm']); }\n\
         function nested() { $x = [self::class, 'm']; $this->fiber = [$x]; $this->self = $this; } }\n\
         $a = new A; $a->keep(); unset($a); var_dump(gc_collect_cycles());\n\
         $a = new A; @$a->nested(); unset($a); var_dump(gc_collect_cycles());",
    );
    assert_eq!(out, "int(2)\nint(2)\n");
}

/// Releasing the last handle of an array releases its elements
/// (`zend_array_destroy`): objects referenced elsewhere become roots, and
/// enough of them trigger a collection right after the releasing op.
#[test]
fn released_array_elements_are_roots_and_fill_the_buffer() {
    let out = run(
        "<?php $o = new stdClass; $a = [$o, [$o]]; $a = null; var_dump(gc_status()['roots']);\n\
         class C { public $s; function __construct() { $this->s = $this; }\n\
         function __destruct() { echo \"C\\n\"; throw new Exception('c'); } }\n\
         $all = []; for ($i = 0; $i < 10001; $i++) $all[] = new stdClass;\n\
         function g() { global $all; $copy = [...$all]; new C;\n\
         try { $copy = null; echo \"not reached\\n\"; } catch (Exception $e) { echo 'caught ', $e->getMessage(), \"\\n\"; } }\n\
         g();",
    );
    assert_eq!(out, "int(1)\nC\ncaught c\n");
}

/// An array whose last handle goes is destroyed in one pass, nested
/// unshared arrays in turn (`zend_array_destroy`): the objects still held
/// elsewhere are buffered once each, whatever the depth, from a variable
/// overwritten at the top level and from a function's variables released
/// at its return. Output from PHP 8.5.12.
#[test]
fn nested_released_arrays_root_what_stays_held() {
    let out = run("<?php $o = new stdClass; $p = new stdClass;\n\
         $a = [1, \"s\", [[$o], [2, [$p, $o]]], $p]; $a = null; var_dump(gc_status()['roots']);\n\
         function f() { $o = new stdClass; $x = [[$o, [$o]], \"t\"]; return $o; }\n\
         $k = f(); var_dump(gc_status()['roots']);");
    assert_eq!(out, "int(2)\nint(3)\n");
}

/// `destructors_014`: the compiled variables released while an exception
/// unwinds a fiber's frame fill the root buffer; the collection runs before
/// a handler is found, and the destructor's exception replaces the one in
/// flight, with it as its previous one.
#[test]
fn collection_while_unwinding_chains_the_exception_in_flight() {
    let out = run(
        "<?php class C { public $s; function __construct() { $this->s = $this; }\n\
         function __destruct() { echo \"C\\n\"; throw new Exception('c'); } }\n\
         $all = []; for ($i = 0; $i < 10001; $i++) $all[] = new stdClass;\n\
         function f() { global $all; $copy = [...$all]; new C; throw new Exception('f'); }\n\
         $fiber = new Fiber(function () {\n\
         try { f(); } catch (Exception $e) { echo $e->getMessage(), ' ', $e->getPrevious()->getMessage(), \"\\n\"; }\n\
         });\n\
         $fiber->start();",
    );
    assert_eq!(out, "C\nc f\n");
}

/// `destructors_015`: the arguments of a native call (`Fiber::start()`) are
/// released after it returns (`zend_vm_stack_free_args`): an argument array
/// released with its last handle buffers the objects it held as roots, the
/// collection that fills the buffer runs at once, and its destructor's
/// exception is thrown by the call.
#[test]
fn released_call_arguments_root_their_objects() {
    let out = run(
        "<?php class C { public $s; function __construct() { $this->s = $this; }\n\
         function __destruct() { echo \"C\\n\"; throw new Exception('c'); } }\n\
         $all = []; for ($i = 0; $i < 20000; $i++) $all[] = new stdClass;\n\
         $fiber = new Fiber(function () { new C; echo \"return\\n\"; });\n\
         try { $fiber->start([...$all]); echo \"not reached\\n\"; } catch (Exception $e) { echo 'caught ', $e->getMessage(), \"\\n\"; }",
    );
    assert_eq!(out, "return\nC\ncaught c\n");
}

/// `fiber-callable-object-outlives-caller`: a fiber keeps the object its
/// callable resolved to (`fci_cache`) until the fiber itself is freed
/// (`zend_fiber_object_free`), not only until its function returns.
#[test]
fn fiber_keeps_its_callable_object_until_freed() {
    let out = run(
        "<?php class A { function __construct(public string $n) {}\n\
         function m() { echo \"m {$this->n}\\n\"; }\n\
         function make() { return new Fiber([A::class, 'm']); }\n\
         function __destruct() { echo \"released {$this->n}\\n\"; } }\n\
         $f = (new A('a'))->make(); $f->start(); echo \"started\\n\"; unset($f); echo \"end\\n\";",
    );
    assert_eq!(out, "m a\nstarted\nreleased a\nend\n");
}

/// Binding a reference (`$a[$i][0] = &$a[$i]`, `$y = &$x`) releases no
/// handle in php-src, so it buffers no possible root.
#[test]
fn binding_references_buffers_no_roots() {
    let out = run(
        "<?php $a = []; for ($i = 0; $i < 3; $i++) { $a[$i] = [[]]; $a[$i][0] = &$a[$i]; }\n\
         $x = [1]; $y = &$x; $z = &$x;\n\
         var_dump(gc_status()['roots']);",
    );
    assert_eq!(out, "int(0)\n");
}

/// `gc_047`: a run finds the cycle alive through the reference the
/// by-reference `foreach` still holds and drops the root; the loop
/// variable is rooted again afterwards (`zend_gc_check_root_tmpvars`), so
/// the cycles are collected once the loop releases it without a GC check.
#[test]
fn live_loop_reference_is_rooted_again_after_a_run() {
    let out = run("<?php $a = [0, 1];\n\
         foreach ($a as &$v) { $a[0] =& $a; $a[1] = array(); $a[1][0] =& $a[1]; $b = 1; $a =& $b;\n\
         var_dump(gc_collect_cycles(), gc_status()['roots']); break; }\n\
         var_dump(gc_collect_cycles());");
    assert_eq!(out, "int(0)\nint(1)\nint(2)\n");
}

/// `gc_023`: the automatic run collects the roots buffered when the
/// threshold was reached, not the root that crossed it
/// (`gc_possible_root_when_full`).
#[test]
fn threshold_run_leaves_the_crossing_root() {
    let out = run("<?php $a = [];\n\
         for ($i = 0; $i < 10001; $i++) { $a[$i] = [[]]; $a[$i][0] = &$a[$i]; }\n\
         unset($a); $s = gc_status();\n\
         var_dump($s['runs'], $s['collected'], $s['roots'], gc_collect_cycles());");
    assert_eq!(out, "int(1)\nint(10000)\nint(1)\nint(1)\n");
}

/// A cycle spanning several node chunks of the collector
/// (`graph::Nodes`). Each object of the ring is freed inside the one
/// before it (`zend_objects_store_del` within `free_obj`, as deep as the
/// ring is long, in php-src too): on a stack of the main thread's size,
/// which an unoptimized build needs for it.
#[test]
fn large_cycle_is_collected() {
    let out = std::thread::Builder::new()
        .stack_size(64 << 20)
        .spawn(|| {
            run("<?php class N { public $next; public $a; }\n\
                 $first = new N; $cur = $first;\n\
                 for ($i = 1; $i < 10000; $i++) { $n = new N; $cur->next = $n; $cur = $n; }\n\
                 $cur->next = $first; unset($first, $cur, $n);\n\
                 var_dump(gc_collect_cycles());\n\
                 $o = new N; var_dump(spl_object_id($o) <= 10000);")
        })
        .and_then(|t| t.join().map_err(|_| std::io::Error::other("panicked")))
        .unwrap_or_default();
    assert_eq!(out, "int(10000)\nbool(true)\n");
}

/// The cycle class of the root-buffer order tests: destructors print ids.
const CYCLE: &str =
    "class C { public $self; function __construct(public $id) { $this->self = $this; }\n\
     function __destruct() { echo $this->id; } }\n";

/// `destructors_005`: a live root in the first slot leaves the buffer when
/// the collection finds it black, and `gc_compact` moves the last root
/// into the hole: the garbage is destructed in the order 2, 0, 1.
#[test]
fn live_root_hole_takes_the_last_root() {
    let out = run(&format!(
        "<?php {CYCLE}$x = new stdClass; $y = $x; unset($y);\n\
         new C(0); new C(1); new C(2); gc_collect_cycles();"
    ));
    assert_eq!(out, "201");
}

/// `new` of a class with a native constructor buffers the object
/// (`ZEND_CALL_RELEASE_THIS`), as a user constructor does. (`Exception`
/// is the bare VM's class with a native constructor; `ArrayObject` gives
/// the same output under `/usr/bin/php8.5 -n`.)
#[test]
fn native_constructor_buffers_the_new_object() {
    let out = run(&format!(
        "<?php {CYCLE}$y = new Exception('x');\n\
         new C(0); new C(1); new C(2); gc_collect_cycles();"
    ));
    assert_eq!(out, "201");
}

/// A closure call releases the closure (`ZEND_CALL_CLOSURE`): with the
/// object its body created with a native constructor, two live roots come
/// before the cycles, and the last two roots move into their slots.
#[test]
fn closure_call_buffers_the_closure() {
    let out = run(&format!(
        "<?php {CYCLE}function t($mk) {{ $x = $mk(); new C(0); new C(1); new C(2); gc_collect_cycles(); echo \"\\n\"; }}\n\
         t(fn() => new stdClass); gc_collect_cycles(); t(fn() => new Exception('x'));"
    ));
    assert_eq!(out, "201\n210\n");
}

/// `$this->m()` passes `$this` without a reference of its own: returning
/// from it buffers no root.
#[test]
fn this_method_call_buffers_no_root() {
    let out = run(&format!(
        "<?php {CYCLE}class A {{ function run() {{ $this->h(); new C(0); new C(1); new C(2); gc_collect_cycles(); }} function h() {{}} }}\n\
         $a = new A; $a->run();"
    ));
    assert_eq!(out, "012");
}

/// The slot of a freed root is the next one reused (LIFO unused list).
#[test]
fn freed_root_slot_is_reused() {
    let out = run(&format!(
        "<?php {CYCLE}new C(0); $f = new stdClass; $g = $f; unset($g); new C(1);\n\
         unset($f); new C(2); gc_collect_cycles();"
    ));
    assert_eq!(out, "021");
}

/// Garbage that is no root is destructed in `gc_collect_white`'s order:
/// the first child is visited next, the others are stacked (php 1, 3, 2).
#[test]
fn non_root_garbage_follows_the_collect_white_walk() {
    let out = run(
        "<?php class E { public $id; public $back; function __destruct() { echo $this->id; } }\n\
         $r = new stdClass; $r->self = $r;\n\
         $r->a = new E; $r->a->id = 1; $r->a->back = $r;\n\
         $r->b = new E; $r->b->id = 2; $r->c = new E; $r->c->id = 3;\n\
         unset($r); gc_collect_cycles();",
    );
    assert_eq!(out, "132");
}

/// A VM whose class `stdClass` makes objects, on nothing but them.
fn with_objects(f: impl FnOnce(&dyn Fn() -> php_runtime::Obj)) {
    let vm = Vm::new(&VmOptions::default(), Box::new(Sink::default()));
    let class = vm.find_class(b"stdClass").expect("stdClass");
    f(&|| crate::object::new_object(class.clone(), Vec::new()));
    drop(vm);
}

/// One handle of `o` of several goes.
fn release_copy(o: &php_runtime::Obj) {
    super::released_held_obj(o);
}

/// The object handles in the root buffer in slot order, 0 for an array. Each
/// root knows its slot.
fn listed() -> Vec<u32> {
    let slot = |i| match ref_roots::root(i)? {
        Root::Object(o) => {
            let d = crate::object::data(&o);
            assert_eq!(d.gc_info(), i);
            Some(d.handle.get())
        }
        Root::Array(a) => {
            assert_eq!(a.gc_root_mark(), i);
            Some(0)
        }
    };
    (1..ref_roots::first_unused()).filter_map(slot).collect()
}

/// Objects and arrays are roots of one buffer: a slot that one left is the
/// next one's, whatever it is, and the last ones move into the holes
/// (`gc_compact`).
#[test]
fn objects_and_arrays_share_the_root_buffer() {
    with_objects(|new| {
        let array = php_runtime::ZArray::from_values([php_runtime::Value::Int(1)]);
        let mut objs: Vec<_> = (0..5).map(|_| Some(new())).collect();
        let h: Vec<u32> = objs
            .iter()
            .flatten()
            .map(|o| crate::object::data(o).handle.get())
            .collect();
        objs.iter().flatten().for_each(release_copy);
        assert_eq!(listed(), h);
        // Buffered once.
        objs.iter().flatten().for_each(release_copy);
        assert_eq!((ref_roots::listed(), ref_roots::len()), (5, 5));
        objs[1] = None;
        objs[2] = None;
        ref_roots::array_released(&array);
        assert_eq!(listed(), [h[0], 0, h[3], h[4]]);
        assert_eq!((array.gc_root_mark(), ref_roots::first_unused()), (3, 6));
        ref_roots::compact(&mut |_, _| {});
        assert_eq!(listed(), [h[0], h[4], 0, h[3]]);
        // An object with the handle of one that was freed is another one.
        let next = new();
        assert!(!super::is_rooted(&next));
        release_copy(&next);
        assert_eq!(crate::object::data(&next).gc_info(), 5);
        drop(array);
        drop(objs);
        assert_eq!(listed(), [crate::object::data(&next).handle.get()]);
    });
}

/// A registered self-containing array that is still referenced is left
/// alone by a collection.
#[test]
fn live_registered_array_is_kept() {
    let sink = Sink::default();
    let mut vm = Vm::new(&VmOptions::default(), Box::new(sink.clone()));
    let a = php_runtime::ZArray::from_values([php_runtime::Value::Int(1)]);
    super::self_array_created(&a);
    vm.run_script(b"<?php var_dump(gc_collect_cycles());", "t.php");
    drop(vm);
    assert_eq!(sink.0.borrow().as_slice(), b"int(0)\n");
    assert_eq!(a.len(), 1);
}

/// `$this` and closures of calls returning in a loop are buffered once
/// (`LAST_ROOT` answers the later returns), and a collection that empties
/// the buffer makes the next return buffer the object again (php-src
/// 8.5: 2, 0, 0, 1, 1, 2).
#[test]
fn returning_this_is_buffered_once_and_again_after_a_collection() {
    let out = run("<?php class A { public $s; function m() { return 1; } }\n\
         $a = new A; $b = new A;\n\
         for ($i = 0; $i < 3; $i++) { $a->m(); $b->m(); }\n\
         var_dump(gc_status()['roots']); var_dump(gc_collect_cycles());\n\
         var_dump(gc_status()['roots']); $a->m(); var_dump(gc_status()['roots']);\n\
         $a->s = $a; $a->m(); unset($a); var_dump(gc_collect_cycles());\n\
         $c = function () { return 2; };\n\
         for ($i = 0; $i < 3; $i++) { $c(); $b->m(); }\n\
         var_dump(gc_status()['roots']);");
    assert_eq!(out, "int(2)\nint(0)\nint(0)\nint(1)\nint(1)\nint(2)\n");
}

/// The last root is recognised by its address alone: once it is freed (its
/// buffer entry removed), an object allocated in its place is buffered
/// when a shared handle of it is released (php-src 8.5: 1, 0, 1,
/// 1, 2, 2, 0, 0, 2).
#[test]
fn a_freed_last_root_does_not_hide_an_object_at_its_address() {
    let out = run("<?php class A { public $s; function m() { return 1; } }\n\
         $a = new A; $a->m(); $x = $a; $a->m(); var_dump(gc_status()['roots']);\n\
         unset($a, $x); var_dump(gc_status()['roots']);\n\
         $b = new A; $b->m(); var_dump(gc_status()['roots']);\n\
         $y = $b; unset($y); var_dump(gc_status()['roots']);\n\
         $c = new A; $d = $c; unset($d); var_dump(gc_status()['roots']);\n\
         $c->m(); $c->m(); var_dump(gc_status()['roots']);\n\
         var_dump(gc_collect_cycles(), gc_status()['roots']);\n\
         $c->m(); $b->m(); var_dump(gc_status()['roots']);");
    assert_eq!(
        out,
        "int(1)\nint(0)\nint(1)\nint(1)\nint(2)\nint(2)\nint(0)\nint(0)\nint(2)\n"
    );
}

/// Freeing a buffered object removes its entry only: `$o = new C;
/// $o->m();` in a loop frees the previous object between buffering the
/// new one (its constructor's return) and the method's return, which then
/// finds the new one buffered. The counts are php-src 8.5's.
#[test]
fn freeing_another_root_keeps_the_last_root() {
    let out = run(
        "<?php class C { public $self; function __construct() {} function m() { return 1; } }\n\
         for ($i = 0; $i < 3; $i++) { $o = new C; $o->m(); }\n\
         var_dump(gc_status()['roots']);\n\
         $o->self = $o; $o->m(); unset($o);\n\
         var_dump(gc_collect_cycles()); var_dump(gc_status()['roots']);\n\
         $p = new C; $p->m(); var_dump(gc_status()['roots']);\n\
         $q = new C; $p->m(); $q->m(); unset($p); $q->m(); var_dump(gc_status()['roots']);",
    );
    assert_eq!(out, "int(1)\nint(1)\nint(0)\nint(1)\nint(1)\n");
}

/// An object says that it is in the root buffer (`GC_ROOTED`) unless the buffer
/// is set aside for a run that is due: what is released then is a root that
/// comes after the run, and once.
#[test]
#[allow(clippy::many_single_char_names)] // four objects, by the order of their release
fn objects_released_while_a_run_is_due_are_roots_after_it() {
    with_objects(|new| {
        let (a, b, c, d) = (new(), new(), new(), new());
        let h = [&a, &b, &c, &d].map(|o| crate::object::data(o).handle.get());
        let rooted = || [&a, &b, &c, &d].map(super::is_rooted);
        let array = php_runtime::ZArray::from_values([php_runtime::Value::Int(1)]);
        release_copy(&a);
        release_copy(&b);
        assert_eq!(rooted(), [true, true, false, false]);
        ref_roots::set_aside();
        assert_eq!(rooted(), [false; 4]);
        release_copy(&c);
        release_copy(&b);
        ref_roots::array_released(&array);
        assert_eq!(rooted(), [false, true, true, false]);
        assert_eq!((listed(), ref_roots::len()), (vec![h[0], h[1]], 4));
        // The run looks at the first two; its destructors release `c` and `d`.
        ref_roots::run_starts();
        assert_eq!(rooted(), [true, true, false, false]);
        release_copy(&c);
        release_copy(&d);
        assert_eq!(rooted(), [true; 4]);
        assert_eq!(listed(), h);
        ref_roots::release_roots(|i| i == 1 || i == 2 || i == 4);
        ref_roots::compact(&mut |_, _| {});
        assert_eq!(rooted(), [false, false, true, false]);
        // After it the late ones: `c` has its place already.
        ref_roots::add_late();
        assert_eq!(listed(), [h[2], h[1], 0]);
        assert_eq!(rooted(), [false, true, true, false]);
        assert_eq!(ref_roots::len(), 3);
        // One that is freed is on neither list any more.
        ref_roots::set_aside();
        let e = new();
        release_copy(&e);
        release_copy(&c);
        drop((c, e));
        assert_eq!((listed(), ref_roots::len()), (vec![h[1], 0], 2));
        ref_roots::add_late();
        assert_eq!((listed(), ref_roots::len()), (vec![h[1], 0], 2));
        ref_roots::clear();
        assert!(!super::is_rooted(&b) && crate::object::data(&b).gc_info() == 0);
    });
}

/// An object held by a returning frame's local arrays (unshared, one
/// nested) and by a caller becomes a possible root as the arrays are
/// released (`zend_array_destroy`), once; `gc_disable()` stops
/// collections, not the recording. (php8.5: `1`, `1` both times.)
#[test]
fn object_in_released_local_arrays_is_buffered_once() {
    let script = "<?php class C { public $self; }\n\
         function f($o) { $a = [$o, [1, $o]]; return 1; }\n\
         $o = new C; $o->self = $o;\n\
         $s = gc_status()['roots'];\n\
         f($o);\n\
         var_dump(gc_status()['roots'] - $s);\n\
         unset($o);\n\
         var_dump(gc_collect_cycles());";
    assert_eq!(run(script), "int(1)\nint(1)\n");
    let disabled = script.replacen("<?php ", "<?php gc_disable(); ", 1);
    assert_eq!(run(&disabled), "int(1)\nint(1)\n");
}

/// gh13670_002.phpt, traced: a destructor sees its run counted in
/// `gc_status()` (`GC_G(gc_runs)++` as a pass starts); the live
/// temporaries buffered again after a run (`zend_gc_check_root_tmpvars`,
/// here a `foreach` loop's array) make no run due before the threshold is
/// adjusted; and the slot that array leaves when it is freed takes the
/// next object root without a threshold check (one buffer, one unused
/// list). Without that the collector ran as the next `foreach` started,
/// thirteen runs in all instead of nine. Expected from php8.5 -n (the
/// final root count is left out: see the trace in the commit message).
#[test]
fn destructor_work_does_not_rerun_the_collector_at_once() {
    let script = "<?php\n\
        register_shutdown_function(function () { global $shutdown; $shutdown = true; });\n\
        class Cycle { public $self; public function __construct() { $this->self = $this; } }\n\
        class Canary { public $self; public function __construct() { $this->self = $this; }\n\
          public function __destruct() { global $shutdown; if (!$shutdown) { $s = gc_status(); echo \"d{$s['runs']},{$s['collected']},{$s['threshold']},{$s['roots']} \"; work(); } } }\n\
        function work() {\n\
            global $objs, $defaultThreshold;\n\
            new Canary();\n\
            for ($i = 0; $i < 100; $i++) { new Cycle(); }\n\
            foreach (array_slice($objs, 0, $defaultThreshold) as $obj) { $o = $obj; }\n\
        }\n\
        $defaultThreshold = gc_status()['threshold'];\n\
        $objs = [];\n\
        for ($i = 0; $i < $defaultThreshold*2; $i++) { $obj = new stdClass; $objs[] = $obj; }\n\
        work();\n\
        foreach ($objs as $obj) { $o = $obj; }\n\
        $s = gc_status();\n\
        echo \"\\n{$s['runs']},{$s['collected']},{$s['threshold']}\\n\";";
    assert_eq!(
        run(script),
        "d2,0,20001,101 d3,100,20001,102 d4,201,10001,102 d5,302,10001,102 \
         d6,403,20001,102 d7,504,20001,102 d8,605,10001,102 d9,706,10001,102 \n\
         9,807,20001\n"
    );
}

/// M2: `gc_status()['buffer_size']` grows like `zend_gc.c` (`gc_collect_white`
/// + `gc_grow_root_buffer`): dynamic-property tables on garbage `stdClass`
/// cycles double the 16384 buffer to 32768, declared-property cycles stay at
/// 16384, and buffering the 16384th root with GC disabled doubles to 32768.
#[test]
fn root_buffer_growth_matches_zend_gc() {
    let run_fresh = |src: &'static str| {
        std::thread::Builder::new()
            .stack_size(16 << 20)
            .spawn(move || run(src))
            .unwrap()
            .join()
            .unwrap()
    };

    let std_out = run_fresh(
        "<?php for ($i = 0; $i < 20000; $i++) { $a = new stdClass(); $a->s = $a; }\n\
         $s = gc_status(); echo \"{$s['runs']},{$s['collected']},{$s['threshold']},{$s['buffer_size']},{$s['roots']}\";",
    );
    assert_eq!(std_out, "1,10000,10001,32768,9999");

    let decl_out = run_fresh(
        "<?php class C { public $s; }\n\
         for ($i = 0; $i < 20000; $i++) { $a = new C(); $a->s = $a; }\n\
         $s = gc_status(); echo \"{$s['runs']},{$s['collected']},{$s['threshold']},{$s['buffer_size']},{$s['roots']}\";",
    );
    assert_eq!(decl_out, "1,10000,10001,16384,9999");

    let boundary_under = run_fresh(
        "<?php gc_disable();\n\
         for ($i = 0; $i < 16384; $i++) { $a = new stdClass(); $a->s = $a; }\n\
         $s = gc_status(); echo \"{$s['buffer_size']},{$s['roots']}\";",
    );
    assert_eq!(boundary_under, "16384,16383");

    let boundary_at = run_fresh(
        "<?php gc_disable();\n\
         for ($i = 0; $i < 16385; $i++) { $a = new stdClass(); $a->s = $a; }\n\
         $s = gc_status(); echo \"{$s['buffer_size']},{$s['roots']}\";",
    );
    assert_eq!(boundary_at, "32768,16384");
}

/// The quick paths of a root that comes or goes leave the buffer the long way
/// leaves: the same slots and counts after a churn of objects, arrays and
/// references, the same runs, and the destructors in the same order.
#[test]
fn quick_roots_leave_what_the_full_paths_leave() {
    let src = r#"<?php
        class N { public $o; public $a; function __construct(public int $n) {}
            function me() { return $this; }
            function __destruct() { if ($this->n % 97 == 0) echo $this->n, ' '; } }
        $x = 12345; $live = [];
        for ($i = 0; $i < 60000; $i++) {
            $x = ($x * 1103515245 + 12345) & 0x7fffffff;
            $k = ($x >> 8) % 400;
            switch (($x >> 20) % 8) {
                case 0: case 1: $live[$k] = new N($i); break;
                case 2: unset($live[$k]); break;
                case 3: $n = new N($i); $n->o = $n; $n = null; break;
                case 4: if (isset($live[$k])) { $live[$k]->o = $live[($k + 7) % 400] ?? null; } break;
                case 5: if (isset($live[$k])) { $live[$k]->me()->a = [$live[$k], [$i]]; } break;
                case 6: $r = [new N($i)]; $q = &$r; $s = $r; unset($q, $s); $r[] = 1; unset($r); break;
                case 7: (function ($p) { $t = [$p]; return $t; })($live[$k] ?? new N($i)); break;
            }
            if ($i % 5000 == 0) {
                $g = gc_status(); echo "\n$i {$g['runs']} {$g['collected']} {$g['roots']}: ";
            }
            if ($i == 30000) gc_collect_cycles();
        }
        $live = []; echo gc_collect_cycles();"#;
    let state = || {
        let limits = super::with_state(|s| (s.threshold, s.buf_size));
        (listed(), ref_roots::first_unused(), limits)
    };
    let on_new_thread = |full: bool| {
        std::thread::spawn(move || {
            ref_roots::without_quick_paths(full);
            let out = run(src);
            (out, state())
        })
        .join()
        .unwrap()
    };
    let (quick, full) = (on_new_thread(false), on_new_thread(true));
    assert!(quick.0.lines().count() > 10, "{}", quick.0);
    assert_eq!(quick, full);
}

/// Values that native code holds until the thread ends (a `thread_local!` of
/// an extension) may be released when this thread's root buffers are gone:
/// their last handles note nothing then.
#[test]
fn last_handles_released_after_the_root_buffers() {
    use php_runtime::{PhpRef, Value, ZArray};
    use std::sync::atomic::{AtomicU32, Ordering};

    static AFTER_THE_BUFFERS: AtomicU32 = AtomicU32::new(0);

    struct Kept(RefCell<Vec<Value>>);

    impl Drop for Kept {
        fn drop(&mut self) {
            if super::STATE.try_with(|_| ()).is_err() {
                AFTER_THE_BUFFERS.fetch_add(1, Ordering::Relaxed);
            }
            let values = std::mem::take(&mut *self.0.borrow_mut());
            // In order: the array and the reference go while the objects
            // they hold are still held here.
            values.into_iter().for_each(drop);
        }
    }

    thread_local! {
        static KEPT: Kept = const { Kept(RefCell::new(Vec::new())) };
    }

    let keep = |with_vm: bool| {
        // First of all, so that it goes last: the thread's locals are
        // destroyed in the reverse order of their first use.
        KEPT.with(|_| ());
        let vm = Vm::new(&VmOptions::default(), Box::new(std::io::sink()));
        let class = vm.find_class(b"stdClass").expect("stdClass");
        let new = || Value::Object(crate::object::new_object(class.clone(), Vec::new()));
        let (a, b) = (new(), new());
        let list = || Value::Array(ZArray::from_values([a.clone(), b.clone()]));
        let in_list = PhpRef::new(list());
        let values = vec![
            list(),
            Value::Reference(PhpRef::new(list())),
            Value::Array(ZArray::from_values([
                Value::Reference(in_list.clone()),
                list(),
            ])),
            Value::Reference(in_list),
            a.clone(),
            b.clone(),
        ];
        KEPT.with(|k| k.0.borrow_mut().extend(values));
        // The buffers are in use before the thread ends.
        drop(list());
        assert!(ref_roots::listed() > 0);
        if with_vm {
            std::mem::forget(vm);
        }
    };
    for with_vm in [false, true] {
        std::thread::spawn(move || keep(with_vm)).join().unwrap();
    }
    assert_eq!(AFTER_THE_BUFFERS.load(Ordering::Relaxed), 2);
}

/// An array or a reference with several handles is one node, found through
/// its `GC_INFO`, or by its address when a root buffer uses that word (a
/// root buffered since the run became due); the word is as it was once the
/// graph is gone.
#[test]
fn a_shared_block_is_one_node() {
    use php_runtime::{PhpRef, Value, ZArray};
    let array = ZArray::from_values([Value::Int(1)]);
    let buffered = ZArray::from_values([Value::Int(2)]);
    let reference = PhpRef::new(Value::Int(3));
    buffered.set_gc_info(7);
    let handles = || {
        [
            Value::Array(array.clone()),
            Value::Array(buffered.clone()),
            Value::Reference(reference.clone()),
        ]
    };
    let root = Value::Array(ZArray::from_values(handles().into_iter().chain(handles())));
    let info = || {
        (
            array.gc_root_mark(),
            buffered.gc_root_mark(),
            reference.gc_mark(),
        )
    };
    let mut g = super::graph::Graph::default();
    assert_eq!(g.add_root(&root), Some(0));
    g.build();
    let children: Vec<u32> = g.children(0).collect();
    assert_eq!(children, [1, 2, 3, 1, 2, 3]);
    assert_eq!((g.len(), g.visited()), (4, 4));
    let node = php_runtime::ref_roots::GC_NODE;
    assert_eq!(info(), (node | 1, 7, node | 3));
    // The pass holds the root alone; the others have a handle here too.
    assert_eq!(g.analyze(), 1);
    assert!(!g.live(0) && g.live(1) && g.live(2) && g.live(3));
    drop(g);
    assert_eq!(info(), (0, 7, 0));
    buffered.set_gc_info(0);
}

/// An array of scalars gets no node, but takes its place in the walk.
#[test]
fn garbage_is_freed_in_the_order_it_is_reached() {
    let out = run(r"<?php
// What a run without destructors frees first shows in the handles given out next.
class N { public $a; public $b; public $c; }
class E {}
function ids($n) { $k = []; for ($i = 0; $i < $n; $i++) { $k[] = new E; } foreach ($k as $o) { var_dump($o); } }
// An array of scalars as the first child: the objects after it are stacked.
function leaf_first($v) { $r = new N; $x = new N; $y = new N; $z = new N;
  $r->a = [$v, 2]; $r->b = $x; $r->c = $y; $x->a = $r; $y->a = [$v]; $y->b = $z; $y->c = $r; $z->a = $r; }
leaf_first(1); var_dump(gc_collect_cycles()); ids(4);
// An object as the first child is visited next.
function object_first($v) { $r = new N; $x = new N; $y = new N; $z = new N;
  $r->a = $x; $r->b = [$v, 2]; $r->c = $y; $x->a = $z; $x->b = [$v]; $x->c = $r; $y->a = $r; $z->a = $r; }
object_first(1); var_dump(gc_collect_cycles()); ids(4);
");
    assert_eq!(
        out,
        "int(6)\nobject(E)#1 (0) {\n}\nobject(E)#3 (0) {\n}\nobject(E)#4 (0) {\n}\nobject(E)#2 (0) {\n}\nint(6)\nobject(E)#4 (0) {\n}\nobject(E)#2 (0) {\n}\nobject(E)#1 (0) {\n}\nobject(E)#3 (0) {\n}\n"
    );
}

/// Garbage that is no root is freed by its last holder or after the roots,
/// also when the free phase buffers it in the slot of a root it has just
/// freed (`$r2`'s, before the turn of the roots behind it).
#[test]
fn garbage_that_is_no_root_is_not_freed_with_the_roots() {
    let out = run(r#"<?php
class N { public $a; public $b; }
function ids($n) { $k = []; for ($i = 0; $i < $n; $i++) { $k[] = $o = new N; echo " ", spl_object_id($o); } echo "\n"; }
// $r1 is the last holder of $r2, which holds the object that $r4 holds too.
function held_by_a_root() { $r1 = new N; $r2 = new N; $r3 = new N; $r4 = new N;
  $r1->a = $r1; $r3->a = $r3; $r4->a = $r4; $r1->b = $r2; $r2->a = new N; $r4->b = $r2->a; }
held_by_a_root(); echo gc_collect_cycles(), ":"; ids(5);
// The object and $r3 hold each other: the one that is freed first frees the other.
function in_a_cycle() { $r1 = new N; $r2 = new N; $r3 = new N;
  $r1->a = $r1; $r1->b = $r2; $r2->a = new N; $r3->a = $r2->a; $r3->a->a = $r3; }
in_a_cycle(); echo gc_collect_cycles(), ":"; ids(4);
"#);
    assert_eq!(out, "5: 4 5 3 1 2\n4: 3 5 2 1\n");
}

/// Entries whose map, key or value alone is garbage, and chains of them.
#[test]
fn weakmap_entries_across_live_and_garbage() {
    let out = run(r#"<?php
class K { public $n; public $o; function __construct($n) { $this->n = $n; } function __destruct() { if ($this->n < 5 || $this->n > 7) { echo "d{$this->n} "; } } }
function show($what, ...$maps) { echo $what, ": ", gc_collect_cycles(); foreach ($maps as $m) { echo " ", count($m); } echo "\n"; }
// Garbage keys whose values lead back to them, in a live map.
$m = new WeakMap;
for ($i = 1; $i <= 4; $i++) { $k = new K($i); $m[$k] = [$k, $i]; }
unset($k); show("keys", $m);
// The value of one map is the key of the next.
$n = new WeakMap; $live = new K(5); $a = new K(6); $b = new K(7);
$m[$live] = [$a]; $n[$a] = [$b, $n]; $m[$b] = [$a, $live]; unset($a, $b);
show("chain", $m, $n);
$live2 = $live; unset($live); show("held", $m, $n);
unset($live2); show("let go", $m, $n);
// A garbage map with a live key, and one that holds itself.
$k = new K(8); (function ($k) { $w = new WeakMap; $w[$k] = [$w, new K(9)]; $s = new WeakMap; $s[$s] = [$s, $w]; })($k);
show("map"); echo $k->n, "\n";
"#);
    assert_eq!(
        out,
        "keys: d1 d2 d3 d4 8 0\n\
         chain: 0 2 1\n\
         held: 0 2 1\n\
         let go: 6 0 0\n\
         map: d9 4\n\
         8\n\
         d8 "
    );
}

/// The numbers a run writes into shared arrays and references are gone after
/// it: they can be buffered, separated and collected later.
#[test]
fn blocks_shared_with_live_values_keep_working() {
    let out = run(r#"<?php
// Arrays and references that garbage and live variables share are as before after each run.
class N { public $a; public $b; }
function garbage(array $shared, &$ref) { $x = new N; $y = new N; $x->a = $shared; $x->b = &$ref; $y->a = $shared; $y->b = $x; $ref[] = 1; $x->a[] = $y; }
$inner = new N; $inner->a = 'inner'; $shared = [$inner, [$inner]]; $ref = [$inner]; $ref[] = &$ref;
for ($i = 0; $i < 3; $i++) { garbage($shared, $ref); echo gc_collect_cycles(), " "; }
echo count($shared), " ", count($ref), " ", $ref[1][0]->a, "\n";
$copy = $shared; $copy[] = 2; echo count($shared), " ", count($copy), "\n";
$self = [$shared]; $self[] = &$self; unset($self); echo gc_collect_cycles(), " ";
unset($ref); echo gc_collect_cycles(), " "; unset($inner); echo gc_collect_cycles(), " ", $shared[1][0]->a, "\n";
$cycle = new N; $cycle->a = $shared; $cycle->b = $cycle; unset($shared, $copy, $cycle); echo gc_collect_cycles(), " ", gc_collect_cycles(), "\n";
"#);
    assert_eq!(
        out,
        "3 3 3 2 5 inner\n\
         2 3\n\
         1 1 0 inner\n\
         4 0\n"
    );
}

/// The first pass leaves the nested data alone, whatever holds it.
#[test]
fn destructors_keep_what_they_reach_for_the_second_pass() {
    let out = run(r#"<?php
class D { public $n; public $a; public $b; function __construct($n) { $this->n = $n; }
  function __destruct() { echo "d{$this->n}[", is_array($this->a) ? count($this->a) : '-', "] "; if ($this->n === 2) { $GLOBALS['kept'] = $this->a; } } }
class P { public $n; public $o; public $p; }
function make($v) { $r = []; $p = new P; $p->n = 'plain'; $q = new P; $q->n = 'alone'; $q->o = $q; $q->p = [$v, [$v]];
  $x = new D(1); $y = new D(2); $z = new D(3);
  $x->a = [$v, $y]; $x->b = &$r; $y->a = [[$v, $v], $p, &$r]; $p->o = $p; $p->p = [$v]; $r[] = $x; $r[] = [$v]; $z->a = [$z, $p]; }
make(1); $before = gc_status()['runs'];
echo gc_collect_cycles(), "\n"; echo gc_status()['runs'] - $before, " ", gc_status()['collected'], "\n";
echo $kept[1]->n, " ", $kept[1]->o === $kept[1] ? 'same' : 'other', " ", count($kept[2]), " ", $kept[2][0]->n, " ", $kept[2][0]->a[1]->n, "\n";
unset($kept); echo gc_collect_cycles(), " ", gc_collect_cycles(), "\n";
"#);
    assert_eq!(
        out,
        "d1[2] d2[3] d3[2] 5\n\
         2 5\n\
         plain same 2 1 2\n\
         9 0\n"
    );
}

/// Runs of the threshold, over roots of every kind.
#[test]
fn a_due_run_collects_arrays_and_references() {
    let out = run(r#"<?php
class N { public $a; public $b; }
function garbage($i) { $x = new N; $x->a = [$i, $x]; $x->b = &$x->a; $s = [$i]; $s[] = &$s; }
$keep = [];
for ($i = 0; $i < 12000; $i++) { garbage($i); if ($i % 100 === 0) { $l = new N; $l->a = [$l, $i]; $keep[] = $l; } }
$s = gc_status(); echo $s['runs'], " ", $s['collected'], " ", $s['threshold'], " ", $s['roots'], "\n";
unset($l); echo gc_collect_cycles(), " "; $sum = 0; foreach ($keep as $l) { $sum += $l->a[1] + ($l->a[0] === $l ? 1 : 0); } echo $sum, "\n";
unset($keep, $l); echo gc_collect_cycles(), " ", gc_status()['roots'], "\n";
"#);
    assert_eq!(
        out,
        "2 29852 10001 4119\n\
         6148 714120\n\
         240 0\n"
    );
}

/// The dynamic properties of an object as an array others held too: once they
/// let go, the table is a root with the object as its only holder, which is no
/// holder from outside. Handles collected, then the next free one, from C.
#[test]
fn a_property_table_that_is_a_root_keeps_nothing() {
    let out = run(r#"<?php
$mk = [
    'cast' => function () { $o = new stdClass; $o->o = $o; $a = (array) $o; unset($o); unset($a); },
    'vars' => function () { $o = new stdClass; $o->o = $o; $o->l = [1]; $a = get_object_vars($o); unset($o); unset($a); },
    'clone' => function () { $o = new stdClass; $o->o = $o; $c = clone $o; unset($o); unset($c); },
    'object' => function () { $a = []; $a['x'] = new stdClass; $o = (object) $a; $a['x']->o = $o; unset($a); unset($o); },
    'two' => function () { $o = new stdClass; $o->x = new stdClass; $o->x->o = $o; $a = (array) $o->x; unset($o, $a); },
    'held' => function () { global $keep; $o = new stdClass; $o->o = $o; $a = (array) $o; $keep = $a; unset($o); unset($a); },
];
foreach ($mk as $n => $f) { gc_collect_cycles(); $f(); echo $n, " ", gc_collect_cycles(), " ", spl_object_id(new stdClass), "\n"; }
"#);
    assert_eq!(
        out,
        "cast 2 7\nvars 2 7\nclone 1 7\nobject 2 8\ntwo 3 8\nheld 0 7\n"
    );
}
