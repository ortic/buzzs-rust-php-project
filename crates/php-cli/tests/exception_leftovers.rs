// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! What an exception in the middle of an operation leaves behind: the
//! arguments of every unfinished call are released
//! (`cleanup_unfinished_calls`), and a dynamic property whose deprecation
//! the error handler turns into an exception is there all the same
//! (`zend_std_write_property`). Expected output: PHP 8.5.

use std::io::Write;
use std::process::{Command, Stdio};

fn check(script: &str, expected: &str) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_php"))
        .args([
            "-n",
            "-d",
            "memory_limit=1G",
            "-d",
            "zend.exception_ignore_args=1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("run php");
    let mut stdin = child.stdin.take().expect("stdin");
    stdin.write_all(script.as_bytes()).expect("send the script");
    drop(stdin);
    let out = child.wait_with_output().expect("wait for php");
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
}

#[test]
fn nested_unfinished_calls_release_their_arguments() {
    check(
        r##"<?php
// An exception in the arguments of a call within another call's.
class Q { static $n = 0; function __construct(public $v) { } function __destruct() { self::$n++; } }
class R { static function s(...$a) { } function m(...$a) { } }
function f(...$a) { }
function two($x, $y) { }
set_error_handler(fn($n, $m) => throw new Exception($m));
foreach (['f(new Q(1), new Q($u));', 'two(new Q(1), new Q($u));', 'two(new Q(1), two(1, $u));', 'two(new Q(1), strlen($u));',
    'array_map(new Q(1), new Q($u));', 'array_filter([new Q(1)], new Q($u));', 'R::s(new Q(1), new Q(2), new Q($u));',
    '(new R)->m(new Q(1), f(new Q(2), f(new Q(3), $u)));', 'new Q(f(new Q(1), new Q(new Q($u))));',
    'f(new Q(1), x: f(y: new Q(2), z: $u));', 'f(...[new Q(1)], ...f(new Q(2), $u));', 'f(f(new Q(1)), new Q(2), f(f(3), $u));',
    '$g = (function () { f(new Q(1), new Q($u)); yield; })(); $g->current();',
    '$f = new Fiber(function () { array_map(fn($x) => 1, [new Q(1), new Q($u)]); }); $f->start();',
    '$g = (function () { try { yield 1; } finally { yield new Q(1) => new Q(2); } })(); $g->current(); unset($g);'] as $c) {
    $f = eval('return function ($n) { $m = ""; for ($i = 0; $i < $n; $i++) { try { ' . $c . ' } catch (Throwable $e) { $m = $e->getMessage(); } } return $m; };');
    $f(100); gc_collect_cycles();
    Q::$n = 0;
    $before = memory_get_usage();
    $m = $f(500); gc_collect_cycles();
    $grown = memory_get_usage() - $before;
    echo $c, " ", Q::$n, " ", $grown > 1500 ? "leaks" : "ok", " ", $m, "\n";
}
"##,
        r##"f(new Q(1), new Q($u)); 500 ok Undefined variable $u
two(new Q(1), new Q($u)); 500 ok Undefined variable $u
two(new Q(1), two(1, $u)); 500 ok Undefined variable $u
two(new Q(1), strlen($u)); 500 ok Undefined variable $u
array_map(new Q(1), new Q($u)); 500 ok Undefined variable $u
array_filter([new Q(1)], new Q($u)); 500 ok Undefined variable $u
R::s(new Q(1), new Q(2), new Q($u)); 1000 ok Undefined variable $u
(new R)->m(new Q(1), f(new Q(2), f(new Q(3), $u))); 1500 ok Undefined variable $u
new Q(f(new Q(1), new Q(new Q($u)))); 500 ok Undefined variable $u
f(new Q(1), x: f(y: new Q(2), z: $u)); 1000 ok Undefined variable $u
f(...[new Q(1)], ...f(new Q(2), $u)); 1000 ok Undefined variable $u
f(f(new Q(1)), new Q(2), f(f(3), $u)); 1000 ok Undefined variable $u
$g = (function () { f(new Q(1), new Q($u)); yield; })(); $g->current(); 500 ok Undefined variable $u
$f = new Fiber(function () { array_map(fn($x) => 1, [new Q(1), new Q($u)]); }); $f->start(); 500 ok Undefined variable $u
$g = (function () { try { yield 1; } finally { yield new Q(1) => new Q(2); } })(); $g->current(); unset($g); 1000 ok Cannot yield from finally in a force-closed generator
"##,
    );
}

#[test]
fn a_dynamic_property_is_created_when_its_deprecation_throws() {
    check(
        r##"<?php
class Q { public $a = 1; }
set_error_handler(function($n, $m) { echo "[$m]"; throw new Exception($m); });
function t($n, $f) { $o = new Q; try { $f($o); } catch (Throwable $e) { echo get_class($e), ":", $e->getMessage(), $e->getPrevious() ? " prev " . $e->getPrevious()->getMessage() : ""; } echo "\n$n: "; echo json_encode((array)$o), "\n"; }
t('write', function($o) { $o->p = 5; });
t('write used', function($o) { $z = $o->p = [5]; });
t('concat', function($o) { $o->p .= "x"; });
t('add', function($o) { $o->p += 3; });
t('coalesce', function($o) { $o->p ??= 3; });
t('preinc', function($o) { ++$o->p; });
t('postinc', function($o) { $z = $o->p++; });
t('dec', function($o) { $o->p--; });
t('dim', function($o) { $o->p[1] = 3; });
t('dim2', function($o) { $o->p[1][2] = 3; });
t('append', function($o) { $o->p[] = 3; });
t('dimop', function($o) { $o->p[1] .= 3; });
t('ref', function($o) { $r = &$o->p; $r = 5; });
t('assignref', function($o) { $q = 7; $o->p = &$q; });
t('assignref2', function($o) { $o->p = &$q; });
t('objobj', function($o) { $o->p->q = 5; });
t('unset', function($o) { unset($o->p[1]); });
t('foreach', function($o) { foreach ([1, 2] as $o->p) { } });
t('list', function($o) { [$o->p, $o->q] = [1, 2]; });
t('byref arg', function($o) { $f = function(&$x) { $x = 9; }; $f($o->p); });
t('dyn name', function($o) { $o->{"a" . "b"} = 4; });
t('static this', function($o) { (function() { $this->zz = 4; })->call($o); });
t('two', function($o) { try { $o->p = 1; } catch (Exception $e) { } $o->p = 2; });
t('refl', function($o) { try { (new ReflectionProperty('Q', 'a'))->setValue($o, 3); } finally { $o->n1 = 3; } });
t('clone with', function($o) { $c = clone($o, ['np' => 3]); });
t('unser', function($o) { $c = unserialize('O:1:"Q":1:{s:2:"zz";i:1;}'); });
t('cast', function($o) { $x = 'p'; $o->$x = 1.5; });
"##,
        r##"[Creation of dynamic property Q::$p is deprecated]Exception:Creation of dynamic property Q::$p is deprecated
write: {"a":1,"p":5}
[Creation of dynamic property Q::$p is deprecated]Exception:Creation of dynamic property Q::$p is deprecated
write used: {"a":1,"p":[5]}
[Creation of dynamic property Q::$p is deprecated]Exception:Creation of dynamic property Q::$p is deprecated
concat: {"a":1,"p":"x"}
[Creation of dynamic property Q::$p is deprecated]Exception:Creation of dynamic property Q::$p is deprecated
add: {"a":1,"p":3}
[Creation of dynamic property Q::$p is deprecated]Exception:Creation of dynamic property Q::$p is deprecated
coalesce: {"a":1,"p":3}
[Creation of dynamic property Q::$p is deprecated]Exception:Creation of dynamic property Q::$p is deprecated
preinc: {"a":1,"p":1}
[Creation of dynamic property Q::$p is deprecated]Exception:Creation of dynamic property Q::$p is deprecated
postinc: {"a":1,"p":1}
[Creation of dynamic property Q::$p is deprecated]Exception:Creation of dynamic property Q::$p is deprecated
dec: {"a":1,"p":null}
[Creation of dynamic property Q::$p is deprecated]Exception:Creation of dynamic property Q::$p is deprecated
dim: {"a":1,"p":null}
[Creation of dynamic property Q::$p is deprecated]Exception:Creation of dynamic property Q::$p is deprecated
dim2: {"a":1,"p":null}
[Creation of dynamic property Q::$p is deprecated]Exception:Creation of dynamic property Q::$p is deprecated
append: {"a":1,"p":null}
[Creation of dynamic property Q::$p is deprecated]Exception:Creation of dynamic property Q::$p is deprecated
dimop: {"a":1,"p":null}
[Creation of dynamic property Q::$p is deprecated]Exception:Creation of dynamic property Q::$p is deprecated
ref: {"a":1,"p":null}
[Creation of dynamic property Q::$p is deprecated]Exception:Creation of dynamic property Q::$p is deprecated
assignref: {"a":1,"p":7}
[Creation of dynamic property Q::$p is deprecated]Exception:Creation of dynamic property Q::$p is deprecated
assignref2: {"a":1,"p":null}
[Creation of dynamic property Q::$p is deprecated]Exception:Creation of dynamic property Q::$p is deprecated
objobj: {"a":1,"p":null}
[Creation of dynamic property Q::$p is deprecated]Exception:Creation of dynamic property Q::$p is deprecated
unset: {"a":1,"p":null}
[Creation of dynamic property Q::$p is deprecated]Exception:Creation of dynamic property Q::$p is deprecated
foreach: {"a":1,"p":1}
[Creation of dynamic property Q::$p is deprecated]Exception:Creation of dynamic property Q::$p is deprecated
list: {"a":1,"p":1}
[Creation of dynamic property Q::$p is deprecated]Exception:Creation of dynamic property Q::$p is deprecated
byref arg: {"a":1,"p":null}
[Creation of dynamic property Q::$ab is deprecated]Exception:Creation of dynamic property Q::$ab is deprecated
dyn name: {"a":1,"ab":4}
[Creation of dynamic property Q::$zz is deprecated]Exception:Creation of dynamic property Q::$zz is deprecated
static this: {"a":1,"zz":4}
[Creation of dynamic property Q::$p is deprecated]
two: {"a":1,"p":2}
[Creation of dynamic property Q::$n1 is deprecated]Exception:Creation of dynamic property Q::$n1 is deprecated
refl: {"a":3,"n1":3}
[Creation of dynamic property Q::$np is deprecated]Exception:Creation of dynamic property Q::$np is deprecated
clone with: {"a":1}
[Creation of dynamic property Q::$zz is deprecated]Exception:Creation of dynamic property Q::$zz is deprecated
unser: {"a":1}
[Creation of dynamic property Q::$p is deprecated]Exception:Creation of dynamic property Q::$p is deprecated
cast: {"a":1,"p":1.5}
"##,
    );
}

/// `ZEND_DO_FCALL` when `#[\Deprecated]`'s or `#[\NoDiscard]`'s notice throws:
/// the call's arguments, object and closure are released.
#[test]
fn a_throwing_notice_abandons_the_call() {
    check(
        r###"<?php
class D { public function __construct(public $n) {} function __destruct() { echo "~{$this->n} "; } }
#[\Deprecated] function dep(...$a) { echo "BODY "; return 1; }
#[\NoDiscard] function nd(...$a) { echo "BODY "; return 1; }
#[\Deprecated] #[\NoDiscard] function both(...$a) { echo "BODY "; return 1; }
function id(...$a) { return $a[0] ?? null; }
class C {
  #[\Deprecated] function m(...$a) { echo "BODY "; }
  #[\Deprecated] static function s(...$a) { echo "BODY "; }
  #[\NoDiscard] function n(...$a) { echo "BODY "; return 2; }
  #[\NoDiscard] function __call($n, $a) { echo "BODY "; return 2; }
  #[\NoDiscard] static function __callStatic($n, $a) { echo "BODY "; return 2; }
  #[\Deprecated] function __destruct() { echo "~C "; }
}
class I { #[\NoDiscard] function __invoke(...$a) { echo "BODY "; return 1; } function __destruct() { echo "~I "; } }
class K { #[\Deprecated] function __construct($x) { echo "BODY "; } function __destruct() { echo "~K "; } }
function t($l, $f) {
  echo "$l: ";
  set_error_handler(function ($no, $m) { throw new Exception($m); });
  try { $f(); echo "ok "; } catch (Throwable $e) { do { echo '[', $e->getMessage(), ' ', $e->getLine(), '] '; } while ($e = $e->getPrevious()); unset($e); }
  restore_error_handler();
  echo "end\n";
}
t('dep', function () { dep(new D(1), new D(2)); });
t('dep used', function () { $x = dep(new D(1)); });
t('nested', function () { id(new D(1), dep(new D(2)), new D(3)); });
t('nested2', function () { id(new D(1), id(new D(4), dep(new D(2)), 5), new D(3)); });
t('inner fn', function () { id(id(new D(9)), both()); });
t('nd', function () { nd(new D(1)); });
t('both', function () { both(new D(1)); });
t('named', function () { dep(a: new D(1), b: new D(2)); });
t('unpack', function () { dep(...[new D(1), new D(2)], ...['k' => new D(3)]); });
t('m', function () { (new C)->m(new D(1)); });
t('s', function () { C::s(new D(1)); });
t('n', function () { (new C)->n(new D(1)); });
t('call', function () { (new C)->zz(new D(1)); });
t('callstatic', function () { C::zz(new D(1)); });
t('invoke', function () { (new I)(new D(1)); });
t('invoke2', function () { (new I)->__invoke(new D(1)); });
t('closure', function () { (#[\Deprecated] function (...$a) { echo "BODY "; })(new D(1)); });
t('closure nd', function () { (#[\NoDiscard] function (...$a) { echo "BODY "; return 1; })(new D(1)); });
t('closure invoke', function () { (#[\NoDiscard] function (...$a) { echo "BODY "; return 1; })->__invoke(new D(1)); });
t('closure in args', function () { id(new D(7), (#[\Deprecated] fn (...$a) => 1)(new D(1))); });
t('new', function () { new K(new D(1)); });
t('new nested', function () { id(new D(5), new K(new D(1))); });
t('closure use', function () { $d = new D('u'); $f = #[\Deprecated] function (...$a) use ($d) { echo 'BODY '; }; unset($d); (fn () => 1)(); $g = $f; unset($f); (function () use (&$g) { $h = $g; $g = null; return $h; })()(new D(1)); });
t('closure invoke dep', function () { (#[\Deprecated] function (...$a) { echo 'BODY '; return 1; })->__invoke(new D(1)); });
t('closure invoke cuf', function () { call_user_func([#[\NoDiscard] function (...$a) { echo 'BODY '; return 1; }, '__invoke'], new D(1)); });
t('call used', function () { $x = id(new D(3), (new C)->zz(new D(1))); });
t('dyn', function () { $f = 'dep'; id(new D(5), $f(new D(1))); });
t('arr', function () { $f = [new C, 'm']; id(new D(5), $f(new D(1))); });
t('cuf', function () { id(new D(5), call_user_func('dep', new D(1))); });
t('cufa', function () { id(new D(5), call_user_func_array('dep', [new D(1)])); });
t('fcc', function () { $f = dep(...); id(new D(5), $f(new D(1))); });
t('map', function () { id(new D(5), array_map('dep', [new D(1)])); });
t('builtin nd', function () { flock(fopen('php://memory', 'r'), LOCK_SH); });
t('dt set', function () { id(new D(5), (new DateTimeImmutable)->setDate(2020, 1, 1)); (new DateTimeImmutable)->setDate(2020, 1, 1); });
t('dt args', function () { id(new D(5), (new DateTimeImmutable)->setTimezone(new DateTimeZone('UTC'))); (new DateTimeImmutable)->setTimezone(new DateTimeZone('UTC')); });
t('gen', function () { foreach ((function () { yield id(new D(1), dep(new D(2))); })() as $x); });
echo "done\n";
"###,
        r###"dep: ~1 ~2 [Function dep() is deprecated 19] end
dep used: ~1 [Function dep() is deprecated 19] end
nested: ~2 ~1 [Function dep() is deprecated 19] end
nested2: ~2 ~4 ~1 [Function dep() is deprecated 19] end
inner fn: ~9 [Function both() is deprecated 19] end
nd: ~1 [The return value of function nd() should either be used or intentionally ignored by casting it as (void) 19] end
both: ~1 [Function both() is deprecated 19] end
named: ~1 ~2 [Function dep() is deprecated 19] end
unpack: ~1 ~2 ~3 [Function dep() is deprecated 19] end
m: ~1 [Method C::__destruct() is deprecated 19] [Method C::m() is deprecated 19] end
s: ~1 [Method C::s() is deprecated 19] end
n: ~1 [Method C::__destruct() is deprecated 19] [The return value of method C::n() should either be used or intentionally ignored by casting it as (void) 19] end
call: ~1 [Method C::__destruct() is deprecated 19] [The return value of method C::zz() should either be used or intentionally ignored by casting it as (void) 19] end
callstatic: ~1 [The return value of method C::zz() should either be used or intentionally ignored by casting it as (void) 19] end
invoke: ~1 ~I [The return value of method I::__invoke() should either be used or intentionally ignored by casting it as (void) 19] end
invoke2: ~1 ~I [The return value of method I::__invoke() should either be used or intentionally ignored by casting it as (void) 19] end
closure: ~1 [Function {closure:{closure:Standard input code:40}:40}() is deprecated 19] end
closure nd: ~1 [The return value of function {closure:{closure:Standard input code:41}:41}() should either be used or intentionally ignored by casting it as (void) 19] end
closure invoke: BODY ~1 ok end
closure in args: ~1 ~7 [Function {closure:{closure:Standard input code:43}:43}() is deprecated 19] end
new: ~1 [Method K::__construct() is deprecated 19] end
new nested: ~1 ~5 [Method K::__construct() is deprecated 19] end
closure use: ~u ~1 [Function {closure:{closure:Standard input code:46}:46}() is deprecated 19] end
closure invoke dep: ~1 [Method Closure::__invoke() is deprecated 19] end
closure invoke cuf: BODY ~1 ok end
call used: BODY ~1 ~3 [Method C::__destruct() is deprecated 19] end
dyn: ~1 ~5 [Function dep() is deprecated 19] end
arr: ~1 ~5 [Method C::__destruct() is deprecated 19] [Method C::m() is deprecated 19] end
cuf: ~1 ~5 [Function dep() is deprecated 19] end
cufa: ~1 ~5 [Function dep() is deprecated 19] end
fcc: ~1 ~5 [Function dep() is deprecated 19] end
map: ~1 ~5 [Function dep() is deprecated 19] end
builtin nd: ok end
dt set: ~5 [The return value of method DateTimeImmutable::setDate() should either be used or intentionally ignored by casting it as (void), as DateTimeImmutable::setDate() does not modify the object itself 19] end
dt args: ~5 [The return value of method DateTimeImmutable::setTimezone() should either be used or intentionally ignored by casting it as (void), as DateTimeImmutable::setTimezone() does not modify the object itself 19] end
gen: ~2 ~1 [Function dep() is deprecated 19] end
done
"###,
    );
}

/// `$closure->__invoke()` of a deprecated closure raises two notices.
#[test]
fn closure_invoke_notices() {
    check(
        r###"<?php
set_error_handler(function ($n, $m) { echo "<$n $m>\n"; return true; });
class A { function g() { return #[\Deprecated("why", since: "2")] function (...$a) { echo "BODY ", count($a), "\n"; return 1; }; } }
$f = #[\Deprecated("msg", since: "1.0")] function (...$a) { echo "BODY ", count($a), "\n"; return 1; };
$f(1);
$f->__invoke(1, 2);
$x = $f->__invoke();
call_user_func([$f, '__invoke'], 1);
call_user_func($f, 1);
array_map([$f, '__invoke'], [1]);
$g = (new A)->g(); $g->__invoke(1); $g(1);
$h = $f->__invoke(...); $h(1);
#[\Deprecated] function dd() { echo "dd\n"; }
$d = dd(...); $d(); $d->__invoke();
(new ReflectionMethod($f, '__invoke'))->invoke($f, 1);
"###,
        r###"<16384 Function {closure:Standard input code:4}() is deprecated since 1.0, msg>
BODY 1
<8192 Method Closure::__invoke() is deprecated since 1.0, msg>
<16384 Function {closure:Standard input code:4}() is deprecated since 1.0, msg>
BODY 2
<8192 Method Closure::__invoke() is deprecated since 1.0, msg>
<16384 Function {closure:Standard input code:4}() is deprecated since 1.0, msg>
BODY 0
<8192 Method Closure::__invoke() is deprecated since 1.0, msg>
<16384 Function {closure:Standard input code:4}() is deprecated since 1.0, msg>
BODY 1
<16384 Function {closure:Standard input code:4}() is deprecated since 1.0, msg>
BODY 1
<8192 Method Closure::__invoke() is deprecated since 1.0, msg>
<16384 Function {closure:Standard input code:4}() is deprecated since 1.0, msg>
BODY 1
<8192 Method Closure::__invoke() is deprecated since 2, why>
<16384 Method A::{closure:A::g():3}() is deprecated since 2, why>
BODY 1
<16384 Method A::{closure:A::g():3}() is deprecated since 2, why>
BODY 1
<16384 Function {closure:Standard input code:4}() is deprecated since 1.0, msg>
BODY 1
<16384 Function dd() is deprecated>
dd
<8192 Method Closure::__invoke() is deprecated>
<16384 Function dd() is deprecated>
dd
<8192 Method Closure::__invoke() is deprecated since 1.0, msg>
<16384 Function {closure:Standard input code:4}() is deprecated since 1.0, msg>
BODY 1
"###,
    );
}

/// `$c['k'][1] = 4` where `$c['k'][1]` is `&$c`: the value replaced is
/// released once the walk is over.
#[test]
fn the_value_replaced_may_hold_the_container() {
    check(
        r###"<?php
class D { public function __construct(public $n) {} function __destruct() { echo "~{$this->n} "; } }
class S { public static $a; public $p; }
function show($l, $v) { echo "$l: ", str_replace("\n", '', print_r($v, true)), "\n"; }
function f() {
  $c = ['k' => ['x', new D('a')]]; $c['k'][] = &$c; $c['k'][2] = 4; show('assign', $c);
  $c = ['k' => ['x', new D('b')]]; $c['k'][] = &$c; $n = 7; $c['k'][2] = &$n; show('assignref', $c);
  $c = ['k' => ['x', new D('c')]]; $c['k'][] = &$c; unset($c['k'][2]); show('unset', $c);
  $c = ['k' => ['x', new D('d')]]; $c['k'][] = &$c; $c['k'][2][0] = 4; show('deep', $c);
  $c = ['k' => ['x', new D('e')]]; $c['k'][] = &$c; $c['k'][2]['k'] = 4; show('deep k', $c);
  $c = ['k' => ['x', new D('f')]]; $c['k'][] = &$c; unset($c['k'][2]['k'][2]); show('deep unset', $c);
  $c = ['k' => ['x', new D('g')]]; $c['k'][] = &$c; unset($c['k'][2]['k']); show('deep unset k', $c);
  $c = ['k' => ['x', new D('h')]]; $c['k'][] = &$c; $c['k'][2]['k'] = $c; show('self', $c);
  $e = ['x', new D('i')]; $e[] = &$e; $e[2][2] = 5; show('e', $e);
  $e = ['x', new D('j')]; $e[] = &$e; $e[2] = null; show('null', $e);
  $e = ['x', new D('k')]; $e[] = &$e; $z = &$n; $z = [1]; $e[2] = $z; show('cvref', $e);
  $e = ['x', new D('l')]; $e[] = &$e; $e[2] .= 'q'; show('concat', $e);
  $o = new S; $o->p = [new D('m')]; $o->p[] = &$o->p; $o->p[1] = 3; show('prop', $o);
  $o = new S; $o->p = [new D('n')]; $o->p[] = &$o->p; unset($o->p[1]); show('prop unset', $o);
  $o = new S; $o->p = [$o]; $o->p[0] = 2; show('prop obj', $o);
  $o = new S; $o->p = [[$o]]; $o->p[0] = 2; show('prop obj2', $o);
  S::$a = [new D('o')]; S::$a[] = &S::$a; S::$a[1] = 3; show('static', S::$a);
  S::$a = ['k' => [new D('p')]]; S::$a['k'][] = &S::$a; S::$a['k'][1] = 3; show('static k', S::$a);
  S::$a = ['k' => [new D('q')]]; S::$a['k'][] = &S::$a; unset(S::$a['k'][1]); show('static unset', S::$a);
  S::$a = ['k' => [new D('r')]]; S::$a['k'][] = &S::$a; $m = 3; S::$a['k'][1] = &$m; show('static ref', S::$a);
  $g = 1; $GLOBALS['gg'] = ['k' => [new D('s')]]; $GLOBALS['gg']['k'][] = &$GLOBALS['gg']; $GLOBALS['gg']['k'][1] = 1; show('globals', $GLOBALS['gg']);
}
f();
set_error_handler(function ($n, $m) { echo "<$m>"; });
f();
gc_collect_cycles();
echo "done\n";
"###,
        r###"~a assign: 4
assignref: Array(    [k] => Array        (            [0] => x            [1] => D Object                (                    [n] => b                )            [2] => 7        ))
~b unset: Array(    [k] => Array        (            [0] => x            [1] => D Object                (                    [n] => c                )        ))
~c deep: Array(    [k] => Array        (            [0] => x            [1] => D Object                (                    [n] => d                )            [2] => Array *RECURSION*        )    [0] => 4)
~d ~e deep k: Array(    [k] => 4)
deep unset: Array(    [k] => Array        (            [0] => x            [1] => D Object                (                    [n] => f                )        ))
~f ~g deep unset k: Array()
self: Array(    [k] => Array        (            [k] => Array                (                    [0] => x                    [1] => D Object                        (                            [n] => h                        )                    [2] => Array *RECURSION*                )        ))
~i e: 5
~j null: 
~k cvref: Array(    [0] => 1)

Warning: Array to string conversion in Standard input code on line 17
~l concat: Arrayq
~m prop: S Object(    [p] => 3)
prop unset: S Object(    [p] => Array        (            [0] => D Object                (                    [n] => n                )        ))
~n prop obj: S Object(    [p] => Array        (            [0] => 2        ))
prop obj2: S Object(    [p] => Array        (            [0] => 2        ))
~o static: 3
~p static k: 3
static unset: Array(    [k] => Array        (            [0] => D Object                (                    [n] => q                )        ))
~q static ref: Array(    [k] => Array        (            [0] => D Object                (                    [n] => r                )            [1] => 3        ))
~s globals: 1
~a assign: 4
assignref: Array(    [k] => Array        (            [0] => x            [1] => D Object                (                    [n] => b                )            [2] => 7        ))
~b unset: Array(    [k] => Array        (            [0] => x            [1] => D Object                (                    [n] => c                )        ))
~c deep: Array(    [k] => Array        (            [0] => x            [1] => D Object                (                    [n] => d                )            [2] => Array *RECURSION*        )    [0] => 4)
~d ~e deep k: Array(    [k] => 4)
deep unset: Array(    [k] => Array        (            [0] => x            [1] => D Object                (                    [n] => f                )        ))
~f ~g deep unset k: Array()
self: Array(    [k] => Array        (            [k] => Array                (                    [0] => x                    [1] => D Object                        (                            [n] => h                        )                    [2] => Array *RECURSION*                )        ))
~i e: 5
~j null: 
~k cvref: Array(    [0] => 1)
<Array to string conversion>~l concat: Arrayq
~m prop: S Object(    [p] => 3)
prop unset: S Object(    [p] => Array        (            [0] => D Object                (                    [n] => n                )        ))
~n prop obj: S Object(    [p] => Array        (            [0] => 2        ))
prop obj2: S Object(    [p] => Array        (            [0] => 2        ))
~r ~o static: 3
~p static k: 3
static unset: Array(    [k] => Array        (            [0] => D Object                (                    [n] => q                )        ))
~q static ref: Array(    [k] => Array        (            [0] => D Object                (                    [n] => r                )            [1] => 3        ))
~s globals: 1
~h ~h done
~r "###,
    );
}

/// The frame of `Closure::__invoke` between an internal function and the
/// closure it calls through it.
#[test]
fn closure_invoke_frames() {
    check(
        r###"<?php
$f = function (&$r, ...$a) { debug_print_backtrace(); $r = 5; var_dump($a); return $r; };
$m = new ReflectionMethod($f, '__invoke');
$q = 1;
var_dump($m->invoke($f, $q, 2)); var_dump($q);
var_dump($m->invokeArgs($f, [&$q, 'n' => 2])); var_dump($q);
call_user_func_array([$f, '__invoke'], [&$q, 3]);
(new ReflectionFunction($f))->invoke($q);
$g = function (int $x) { return $x; };
foreach ([fn() => (new ReflectionMethod($g, '__invoke'))->invoke($g, 'a'), fn() => (new ReflectionMethod($g, '__invoke'))->invoke($g)] as $t) try { $t(); } catch (Error $e) { echo $e->getMessage(), "\n", $e->getTraceAsString(), "\n"; }
function show() { foreach (debug_backtrace() as $t) echo $t['class'] ?? '-', $t['type'] ?? '', $t['function'], '(', count($t['args']), ')', isset($t['object']) ? get_class($t['object']) : '', isset($t['line']) ? ":{$t['line']}" : '', ' '; echo "\n"; }
$s = function ($a = 0, $b = 0) { show(); return $a <=> $b; };
$i = [$s, '__invoke'];
$x = [2, 1]; usort($x, $i); array_map($i, [1]); array_filter([1], $i); array_walk($x, $i); array_reduce([1], $i);
preg_replace_callback('/a/', function ($m) { show(); return 'b'; }, 'a'); preg_replace_callback('/a/', [function ($m) { show(); return 'b'; }, '__invoke'], 'a');
iterator_apply(new ArrayIterator([1]), $i, [1, 2]);
class W { function __invoke($x = 0) { show(); } } $w = Closure::fromCallable(new W); array_map([$w, '__invoke'], [1]); $w->__invoke(1); $wi = $w->__invoke(...); $wi(2);
(new ReflectionMethod($w, '__invoke'))->invoke($w, 1);
array_map([strlen(...), '__invoke'], ['a']);
register_shutdown_function($i, 1); spl_autoload_register($i); class_exists('Nope');
$gen = [function () { show(); yield 1; }, '__invoke']; foreach (call_user_func_array($gen, []) as $_); foreach (array_map($gen, [1]) as $g2) foreach ($g2 as $_);
$fb = new Fiber($i); $fb->start(1);
$th = [function () { throw new Exception('x'); }, '__invoke']; try { array_map($th, [1]); } catch (Exception $e) { echo $e->getTraceAsString(), "\n"; }
set_error_handler($i); echo $undef; restore_error_handler();
ob_start([function ($b) { return strtoupper($b); }, '__invoke']); echo "abc\n"; ob_end_flush();
"###,
        r###"
Warning: Closure::__invoke(): Argument #1 ($r) must be passed by reference, value given in Standard input code on line 5
#0 [internal function]: {closure:Standard input code:2}(1, 2)
#1 [internal function]: Closure->__invoke(1, 2)
#2 Standard input code(5): ReflectionMethod->invoke(Object(Closure), 1, 2)
array(1) {
  [0]=>
  int(2)
}
int(5)
int(1)
#0 [internal function]: {closure:Standard input code:2}(1, n: 2)
#1 [internal function]: Closure->__invoke(1, n: 2)
#2 Standard input code(6): ReflectionMethod->invokeArgs(Object(Closure), Array)
array(1) {
  ["n"]=>
  int(2)
}
int(5)
int(5)
#0 Standard input code(7): {closure:Standard input code:2}(5, 3)
#1 Standard input code(7): Closure->__invoke(5, 3)
array(1) {
  [0]=>
  int(3)
}

Warning: {closure:Standard input code:2}(): Argument #1 ($r) must be passed by reference, value given in Standard input code on line 8
#0 [internal function]: {closure:Standard input code:2}(5)
#1 Standard input code(8): ReflectionFunction->invoke(5)
array(0) {
}
{closure:Standard input code:9}(): Argument #1 ($x) must be of type int, string given
#0 [internal function]: {closure:Standard input code:9}()
#1 [internal function]: Closure->__invoke()
#2 Standard input code(10): ReflectionMethod->invoke()
#3 Standard input code(10): {closure:Standard input code:10}()
#4 {main}
Too few arguments to function {closure:Standard input code:9}(), 0 passed and exactly 1 expected
#0 [internal function]: {closure:Standard input code:9}()
#1 [internal function]: Closure->__invoke()
#2 Standard input code(10): ReflectionMethod->invoke()
#3 Standard input code(10): {closure:Standard input code:10}()
#4 {main}
-show(0):12 -{closure:Standard input code:12}(2) Closure->__invoke(2)Closure -usort(2):14 
-show(0):12 -{closure:Standard input code:12}(1) Closure->__invoke(1)Closure -array_map(2):14 
-show(0):12 -{closure:Standard input code:12}(1) Closure->__invoke(1)Closure -array_filter(2):14 
-show(0):12 -{closure:Standard input code:12}(2) Closure->__invoke(2)Closure -array_walk(2):14 
-show(0):12 -{closure:Standard input code:12}(2) Closure->__invoke(2)Closure -array_walk(2):14 
-show(0):12 -{closure:Standard input code:12}(2) Closure->__invoke(2)Closure -array_reduce(2):14 
-show(0):15 -{closure:Standard input code:15}(1) -preg_replace_callback(3):15 
-show(0):15 -{closure:Standard input code:15}(1) Closure->__invoke(1)Closure -preg_replace_callback(3):15 
-show(0):12 -{closure:Standard input code:12}(2) Closure->__invoke(2)Closure -iterator_apply(3):16 
-show(0):17 W->__invoke(1)W Closure->__invoke(1)Closure -array_map(2):17 
-show(0):17 W->__invoke(1)W:17 Closure->__invoke(1)Closure:17 
-show(0):17 W->__invoke(1)W:17 
-show(0):17 W->__invoke(1)W Closure->__invoke(1)Closure ReflectionMethod->invoke(2)ReflectionMethod:18 
-show(0):12 -{closure:Standard input code:12}(1):20 Closure->__invoke(1)Closure -class_exists(1):20 
-show(0):21 -{closure:Standard input code:21}(0):21 
-show(0):21 -{closure:Standard input code:21}(1):21 
-show(0):12 -{closure:Standard input code:12}(1) Closure->__invoke(1)Closure Fiber->start(1)Fiber:22 
#0 [internal function]: {closure:Standard input code:23}()
#1 [internal function]: Closure->__invoke()
#2 Standard input code(23): array_map()
#3 {main}
-show(0):12 -{closure:Standard input code:12}(4):24 Closure->__invoke(4)Closure:24 
ABC
-show(0):12 -{closure:Standard input code:12}(1) Closure->__invoke(1)Closure 
"###,
    );
}

/// The closure of a `__call`/`__callStatic` trampoline has a frame of its own
/// (`zend_closure_call_magic`) and passes the called name on, through
/// `Closure::__invoke` too.
#[test]
fn trampoline_closure_frames() {
    check(
        r###"<?php
function show() { foreach (debug_backtrace() as $t) echo $t['class'] ?? '-', $t['type'] ?? '', $t['function'], '(', json_encode($t['args'] ?? []), ')', isset($t['object']) ? get_class($t['object']) : '', isset($t['line']) ? ":{$t['line']}" : '', ' '; echo "\n"; }
class M { function __call($n, $a) { show(); return 1; } static function __callStatic($n, $a) { show(); return 1; } function in() { $f = $this->hid(...); $f(1); array_map($f, [1]); } }
class N extends M {}
$m = new N;
$f = $m->zz(...); $f(1); $f(1, k: 2); $f->__invoke(1); call_user_func($f, 1); array_map($f, [1]);
$g = N::yy(...); $g(1); $g->__invoke(1); call_user_func($g, 1); array_map($g, [1]); array_filter([1], $g); preg_replace_callback('/a/', $g, 'a');
array_map(Closure::fromCallable([$m, 'pp']), [1]); array_map(Closure::fromCallable('M::qq'), [1]); $h = Closure::fromCallable([$m, 'pp']); $h(1);
$m->in(); (new ReflectionFunction($f))->invoke(1); (new ReflectionMethod($f, '__invoke'))->invoke($f, 1); call_user_func_array($f, ['x' => 1]); iterator_apply(new ArrayIterator([1]), $f, [1]);
array_map([$m, 'zz'], [1]); array_map('N::yy', [1]); array_map(['N', 'yy'], [1]);
"###,
        r###"-show([]):3 M->__call(["zz",[1]])N M->zz([1])N:6 
-show([]):3 M->__call(["zz",{"0":1,"k":2}])N M->zz({"0":1,"k":2})N:6 
-show([]):3 M->__call(["zz",[1]])N M->zz([1])N:6 Closure->__invoke([1])Closure:6 
-show([]):3 M->__call(["zz",[1]])N M->zz([1])N:6 
-show([]):3 M->__call(["zz",[1]])N M->zz([1])N -array_map([{},[1]]):6 
-show([]):3 M::__callStatic(["yy",[1]]) M::yy([1]):7 
-show([]):3 M::__callStatic(["yy",[1]]) M::yy([1]):7 Closure->__invoke([1])Closure:7 
-show([]):3 M::__callStatic(["yy",[1]]) M::yy([1]):7 
-show([]):3 M::__callStatic(["yy",[1]]) M::yy([1]) -array_map([{},[1]]):7 
-show([]):3 M::__callStatic(["yy",[1]]) M::yy([1]) -array_filter([[1],{}]):7 
-show([]):3 M::__callStatic(["yy",[["a"]]]) M::yy([["a"]]) -preg_replace_callback(["\/a\/",{},"a"]):7 
-show([]):3 M->__call(["pp",[1]])N M->pp([1])N -array_map([{},[1]]):8 
-show([]):3 M::__callStatic(["qq",[1]]) M::qq([1]) -array_map([{},[1]]):8 
-show([]):3 M->__call(["pp",[1]])N M->pp([1])N:8 
-show([]):3 M->__call(["hid",[1]])N M->hid([1])N:3 M->in([])N:9 
-show([]):3 M->__call(["hid",[1]])N M->hid([1])N -array_map([{},[1]]):3 M->in([])N:9 
-show([]):3 M->__call(["zz",[1]])N M->zz([1])N ReflectionFunction->invoke([1])ReflectionFunction:9 
-show([]):3 M->__call(["zz",[1]])N M->zz([1])N Closure->__invoke([1])Closure ReflectionMethod->invoke([{},1])ReflectionMethod:9 
-show([]):3 M->__call(["zz",{"x":1}])N M->zz({"x":1})N:9 
-show([]):3 M->__call(["zz",[1]])N M->zz([1])N -iterator_apply([{"0":1},{},[1]]):9 
-show([]):3 M->__call(["zz",[1]])N -array_map([[{},"zz"],[1]]):10 
-show([]):3 M::__callStatic(["yy",[1]]) -array_map(["N::yy",[1]]):10 
-show([]):3 M::__callStatic(["yy",[1]]) -array_map([["N","yy"],[1]]):10 
"###,
    );
}

/// ... and is an internal function to `#[\Deprecated]` and `#[\NoDiscard]`.
#[test]
fn trampoline_closure_notices() {
    check(
        r###"<?php
set_error_handler(function ($n, $m) { echo "<$n $m>\n"; return true; });
class P { #[\Deprecated("old")] function __call($n, $a) { echo "$n ", json_encode($a), "\n"; return $a; } #[\NoDiscard] static function __callStatic($n, $a) { echo "$n ", json_encode($a), "\n"; return 5; } }
$p = new P; $p->a(1); $f = $p->b(...); $f(1); $f->__invoke(2); array_map($f, [3]); array_map([$f, '__invoke'], [4]); call_user_func([$f, '__invoke'], 5, 6); call_user_func($f, x: 7);
$g = P::c(...); $g(1); P::d(1); (void)$g(2); $x = $g(3); array_map($g, [4]); $g->__invoke(5); $h = $f->__invoke(...); $h(8); var_dump($h == $f, $h === $f);
var_dump((new ReflectionFunction($f))->getName(), is_callable([$f, '__invoke'], false, $nm), $nm); $k = Closure::fromCallable([$f, '__invoke']); $k(9); var_dump($f->call($p, 1)); $b = Closure::bind($f, new P); $b(10);
register_shutdown_function([$f, '__invoke'], 11); register_shutdown_function($f, 12);
set_error_handler(function ($n, $m) { throw new Exception($m); });
class DD { function __destruct() { echo "~\n"; } }
foreach ([fn() => $f(new DD), fn() => $f->__invoke(new DD), fn() => array_map($f, [new DD]), fn() => array_map([$f, '__invoke'], [new DD]), fn() => $p->a(new DD)] as $t) try { $t(); } catch (Exception $e) { echo $e->getMessage(), "\n"; unset($e); }
restore_error_handler();
"###,
        r###"<16384 Method P::a() is deprecated, old>
a [1]
<8192 Method P::b() is deprecated, old>
<16384 Method P::__call() is deprecated, old>
b [1]
<8192 Method Closure::__invoke() is deprecated, old>
<8192 Method P::b() is deprecated, old>
<16384 Method P::__call() is deprecated, old>
b [2]
<8192 Method P::b() is deprecated, old>
<16384 Method P::__call() is deprecated, old>
b [3]
<8192 Method Closure::__invoke() is deprecated, old>
<8192 Method P::b() is deprecated, old>
<16384 Method P::__call() is deprecated, old>
b [4]
<8192 Method Closure::__invoke() is deprecated, old>
<8192 Method P::b() is deprecated, old>
<16384 Method P::__call() is deprecated, old>
b [5,6]
<8192 Method P::b() is deprecated, old>
<16384 Method P::__call() is deprecated, old>
b {"x":7}
c [1]
<512 The return value of method P::d() should either be used or intentionally ignored by casting it as (void)>
d [1]
c [2]
c [3]
c [4]
c [5]
<8192 Method P::b() is deprecated, old>
<16384 Method P::__call() is deprecated, old>
b [8]
bool(true)
bool(true)
string(1) "b"
bool(true)
string(17) "Closure::__invoke"
<8192 Method P::b() is deprecated, old>
<16384 Method P::__call() is deprecated, old>
b [9]
<8192 Method P::b() is deprecated, old>
<16384 Method P::__call() is deprecated, old>
b [1]
array(1) {
  [0]=>
  int(1)
}
<8192 Method P::b() is deprecated, old>
<16384 Method P::__call() is deprecated, old>
b [10]
~
Method P::b() is deprecated, old
~
Method Closure::__invoke() is deprecated, old
~
Method P::b() is deprecated, old
~
Method Closure::__invoke() is deprecated, old
~
Method P::a() is deprecated, old
<8192 Method Closure::__invoke() is deprecated, old>
<8192 Method P::b() is deprecated, old>
<16384 Method P::__call() is deprecated, old>
b [11]
<8192 Method P::b() is deprecated, old>
<16384 Method P::__call() is deprecated, old>
b [12]
"###,
    );
}

/// Backtraces of the calls the engine and the builtins make: magic methods,
/// destructors, iterators, `ArrayAccess`, property hooks; `print_r` writes
/// after what `__debugInfo()` wrote.
#[test]
fn frames_of_calls_the_engine_makes() {
    check(
        r###"<?php
function show() { foreach (debug_backtrace() as $t) echo $t['class'] ?? '-', $t['type'] ?? '', $t['function'], '(', implode(',', array_map(fn($a) => is_object($a) ? get_class($a) : json_encode($a), $t['args'] ?? [])), ')', isset($t['object']) ? get_class($t['object']) : '', isset($t['line']) ? ":{$t['line']}" : '', ' '; echo "\n"; }
class M { function __call($n, $a) { show(); return 1; } static function __callStatic($n, $a) { show(); return 1; }
 private function priv($x) { show(); } static function st(...$a) { show(); } function inst(...$a) { show(); } 
 function in() { array_map([$this, 'priv'], [1]); array_map('self::st', [1]); array_map([$this, 'parent::x'] , []); }
 function __get($n) { show(); return null; } function __set($n, $v) { show(); } function __isset($n) { show(); return true; } function __unset($n) { show(); }
 function __toString() { show(); return 's'; } function __invoke(...$a) { show(); return 1; } function __clone() { show(); } function __debugInfo() { show(); return []; }
 function __serialize(): array { show(); return []; } function __unserialize(array $d): void { show(); } }
class N extends M { function __destruct() { show(); } }
$m = new M;
array_map([$m, 'zz'], [1]); array_map('M::yy', [1]); array_map(['M', 'yy'], [1]); array_map([$m, 'priv'], [1]);
array_map($m, [1]); array_map([$m, '__invoke'], [1]); array_map($m->zz(...), [1]); array_map($m->inst(...), [1]);
try { $m->in(); } catch (Error $e) { echo $e->getMessage(), "\n", $e->getTraceAsString(), "\n"; }
call_user_func([$m, 'zz'], 1, 2); call_user_func_array([$m, 'zz'], ['a' => 1]); call_user_func('M::yy', 1);
(new ReflectionMethod($m, 'inst'))->invoke($m, 1); (new ReflectionMethod($m, 'priv'))->invoke($m, 1); (new ReflectionMethod('M', '__call'))->invoke($m, 'q', [1]);
(new ReflectionClass('M'))->getMethod('st')->getClosure()(1);
$m->a; $m->a = 1; isset($m->a); empty($m->a); unset($m->a); $m->a['x'] ?? 1; $m->a .= 'x'; $m->a ??= 1;
echo strlen($m), "\n"; "$m"; $m . 'x'; in_array('s', [$m]); str_replace('a', $m, 'abc'); implode(',', [$m, $m]); (string)$m; $m == 's';
clone $m; var_dump($m); print_r($m); serialize($m); unserialize('O:1:"M":0:{}'); json_encode([new M]); iterator_apply(new ArrayIterator([1]), [$m, 'zz']);
$n = new N; unset($n); $n = new N; $n = null; (function () { $n = new N; })(); array_map(fn($x) => new N, [1]); $a = [new N]; array_pop($a); $a = [new N]; array_splice($a, 0);
$c = Closure::bind(function () { show(); }, $m, 'M'); $c(); $c->call(new N, 1); $c->bindTo(null)?->__invoke(); (new ReflectionFunction($c))->invoke(1);
class It implements IteratorAggregate { function getIterator(): Iterator { show(); yield 1; } } foreach (new It as $_); iterator_to_array(new It); [...new It]; (function () { yield from new It; })()->current();
class AA implements ArrayAccess, Countable { function offsetGet($o): mixed { show(); return 1; } function offsetSet($o, $v): void { show(); } function offsetExists($o): bool { show(); return true; } function offsetUnset($o): void { show(); } function count(): int { show(); return 1; } }
$x = new AA; $x[1]; $x[1] = 2; $x[] = 3; isset($x[1]); empty($x[1]); unset($x[1]); count($x); array_map('count', [$x]); $x[1] ?? 0; $x[1] .= 'a'; [$l] = $x; array_key_exists(0, [$x]);
class H { public $p { get { show(); return 1; } set { show(); $this->p = $value; } } } $h = new H; $h->p = 1; $h->p; $h->p++; json_encode($h); var_export($h); foreach ($h as $v); (new ReflectionProperty('H', 'p'))->getValue($h); (new ReflectionProperty('H', 'p'))->setValue($h, 3); get_object_vars($h);
"###,
        r###"-show():3 M->__call("zz",[1])M -array_map([{},"zz"],[1]):11 
-show():3 M::__callStatic("yy",[1]) -array_map("M::yy",[1]):11 
-show():3 M::__callStatic("yy",[1]) -array_map(["M","yy"],[1]):11 
-show():3 M->__call("priv",[1])M -array_map([{},"priv"],[1]):11 
-show():7 M->__invoke(1)M -array_map(M,[1]):12 
-show():7 M->__invoke(1)M -array_map([{},"__invoke"],[1]):12 
-show():3 M->__call("zz",[1])M M->zz(1)M -array_map(Closure,[1]):12 
-show():4 M->inst(1)M -array_map(Closure,[1]):12 
-show():4 M->priv(1)M -array_map([{},"priv"],[1]):5 M->in()M:13 

Deprecated: Use of "self" in callables is deprecated in Standard input code on line 5
-show():4 M::st(1) -array_map("self::st",[1]):5 M->in()M:13 
array_map(): Argument #1 ($callback) must be a valid callback or null, cannot access "parent" when current class scope has no parent
#0 Standard input code(5): array_map()
#1 Standard input code(13): M->in()
#2 {main}
-show():3 M->__call("zz",[1,2])M:14 
-show():3 M->__call("zz",{"a":1})M:14 
-show():3 M::__callStatic("yy",[1]):14 
-show():4 M->inst(1)M ReflectionMethod->invoke(M,1)ReflectionMethod:15 
-show():4 M->priv(1)M ReflectionMethod->invoke(M,1)ReflectionMethod:15 
-show():3 M->__call("q",[1])M ReflectionMethod->invoke(M,"q",[1])ReflectionMethod:15 
-show():4 M::st(1):16 
-show():6 M->__get("a")M:17 
-show():6 M->__set("a",1)M:17 
-show():6 M->__isset("a")M:17 
-show():6 M->__isset("a")M:17 
-show():6 M->__get("a")M:17 
-show():6 M->__unset("a")M:17 
-show():6 M->__isset("a")M:17 
-show():6 M->__get("a")M:17 
-show():6 M->__get("a")M:17 
-show():6 M->__set("a","x")M:17 
-show():6 M->__isset("a")M:17 
-show():6 M->__get("a")M:17 
-show():6 M->__set("a",1)M:17 
-show():7 M->__toString()M:18 
1
-show():7 M->__toString()M:18 
-show():7 M->__toString()M:18 
-show():7 M->__toString()M -in_array("s",[{}]):18 
-show():7 M->__toString()M -str_replace("a",M,"abc"):18 
-show():7 M->__toString()M -implode(",",[{},{}]):18 
-show():7 M->__toString()M -implode(",",[{},{}]):18 
-show():7 M->__toString()M:18 
-show():7 M->__toString()M:18 
-show():7 M->__clone()M:19 
-show():7 M->__debugInfo()M -var_dump(M):19 
object(M)#1 (0) {
}
-show():7 M->__debugInfo()M -print_r(M):19 
M Object
(
)
-show():8 M->__serialize()M -serialize(M):19 
-show():8 M->__unserialize([])M -unserialize("O:1:\"M\":0:{}"):19 
-show():3 M->__call("zz",[])M -iterator_apply(ArrayIterator,[{},"zz"]):19 
-show():9 N->__destruct()N:20 
-show():9 N->__destruct()N:20 
-show():9 N->__destruct()N:20 
-show():9 N->__destruct()N:20 
-show():9 N->__destruct()N:20 
-show():9 N->__destruct()N -array_splice([],0):20 
-show():21 M->{closure:Standard input code:21}()M:21 
-show():21 N->{closure:Standard input code:21}(1)N Closure->call(N,1)Closure:21 
-show():9 N->__destruct()N:21 
-show():21 M::{closure:Standard input code:21}():21 Closure->__invoke()Closure:21 
-show():21 M->{closure:Standard input code:21}(1)M ReflectionFunction->invoke(1)ReflectionFunction:21 
-show():22 It->getIterator()It:22 
-show():22 It->getIterator()It -iterator_to_array(It):22 
-show():22 It->getIterator()It:22 
-show():22 It->getIterator()It:22 -{closure:Standard input code:22}() Generator->current()Generator:22 
-show():23 AA->offsetGet(1)AA:24 
-show():23 AA->offsetSet(1,2)AA:24 
-show():23 AA->offsetSet(null,3)AA:24 
-show():23 AA->offsetExists(1)AA:24 
-show():23 AA->offsetExists(1)AA:24 
-show():23 AA->offsetGet(1)AA:24 
-show():23 AA->offsetUnset(1)AA:24 
-show():23 AA->count()AA:24 
-show():23 AA->count()AA -count(AA) -array_map("count",[{}]):24 
-show():23 AA->offsetExists(1)AA:24 
-show():23 AA->offsetGet(1)AA:24 
-show():23 AA->offsetGet(1)AA:24 
-show():23 AA->offsetSet(1,"1a")AA:24 
-show():23 AA->offsetGet(0)AA:24 
-show():25 H->$p::set(1)H:25 
-show():25 H->$p::get()H:25 
-show():25 H->$p::get()H:25 
-show():25 H->$p::set(2)H:25 
-show():25 H->$p::get()H -json_encode(H):25 
-show():25 H->$p::get()H -var_export(H):25 
\H::__set_state(array(
   'p' => 1,
))-show():25 H->$p::get()H:25 
-show():25 H->$p::get()H ReflectionProperty->getValue(H)ReflectionProperty:25 
-show():25 H->$p::set(3)H ReflectionProperty->setValue(H,3)ReflectionProperty:25 
-show():25 H->$p::get()H -get_object_vars(H):25 
"###,
    );
}
