// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! What a method call, a class constant and a class name find the first
//! time an op runs in a request, and the second: visibility from each
//! scope, private methods of the calling scope, `__call()`, traits, enums,
//! typed and deprecated constants, autoloading. Expected output from
//! `php8.5 -n`.

use std::process::Command;

const SCRIPT: &str = r#"
class A {
    private const P = 'A::P'; protected const Q = 'A::Q'; const R = [1, 'x' => 2]; const S = self::P . '!';
    const string T = 'typed'; #[\Deprecated] const D = 'dep'; const float F = 3;
    private function priv() { return __METHOD__; }
    protected function prot() { return __METHOD__; }
    public function pub() { return __METHOD__; }
    public function viaA($o) { return [$o->priv(), $o->prot(), $o->pub()]; }
    static function consts() { return [self::P, static::Q, self::R, self::S, static::T, self::D, self::F]; }
    static function st() { return static::class; }
}
class B extends A {
    private const P = 'B::P'; protected const Q = 'B::Q';
    private function priv() { return __METHOD__; }
    protected function prot() { return __METHOD__; }
    public function pub() { return __METHOD__; }
    public function viaB($o) { return [$o->priv(), $o->prot(), $o->pub()]; }
    static function c2() { return [self::P, parent::Q, static::Q, A::Q]; }
}
class C extends B { public function priv() { return __METHOD__; } public function __invoke() { return 'inv'; } }
class M { private function hid() { return 1; } public function __call($n, $a) { return "call $n"; } function in() { return [$this->hid(), $this->Hid(), $this->nope()]; } }
interface I { const X = 'I::X'; }
class J implements I { function x() { return [self::X, static::X, I::X, J::X, \I::X, i::X]; } }
trait T { const TC = 'tc'; private function tp() { return self::TC . __CLASS__ . static::class; } function tq() { return $this->tp(); } }
class U1 { use T; } class U2 { use T; }
enum E: string { case One = '1'; const Z = self::One; static function z() { return self::Z->value . self::One->name; } }
class Outer { protected function p2() { return 'p2'; } } class S1 extends Outer { function go($o) { return $o->p2(); } } class S2 extends Outer {}
set_error_handler(function ($n, $m) { echo "[$m]\n"; return true; });
function t($f) { try { echo json_encode($f()), "\n"; } catch (\Throwable $e) { echo get_class($e), ': ', $e->getMessage(), "\n"; } }
for ($i = 0; $i < 2; $i++) {
    foreach ([new A, new B, new C] as $o) { t(fn () => $o->viaA($o)); }
    foreach ([new B, new C] as $o) { t(fn () => $o->viaB($o)); }
    t(fn () => (new B)->viaB(new A));
    foreach (['A', 'B', 'C'] as $c) { t(fn () => $c::consts()); t(fn () => $c::st()); }
    t(fn () => B::c2()); t(fn () => C::c2());
    t(fn () => (new A)->priv()); t(fn () => (new C)->priv()); t(fn () => (new B)->prot()); t(fn () => (new B)->PUB());
    t(fn () => A::P); t(fn () => B::Q); t(fn () => A::T); t(fn () => A::NOPE); t(fn () => A::D); t(fn () => A::F);
    t(fn () => (new M)->in()); t(fn () => (new M)->hid());
    t(fn () => (new J)->x()); t(fn () => T::TC); t(fn () => U1::TC); t(fn () => (new U1)->tq()); t(fn () => (new U2)->tq());
    t(fn () => E::z()); t(fn () => E::Z);
    t(fn () => (new C)->__invoke()); t(fn () => (fn () => 5)->__invoke());
    t(fn () => (new S1)->go(new S2)); t(fn () => (new S2)->p2());
    t(fn () => new Missing); t(fn () => Missing::X); t(fn () => Missing::f()); t(fn () => A::st(...)());
    t(fn () => (new A)->none()); t(fn () => (new B)->st());
}
spl_autoload_register(function ($c) { echo "load $c\n"; if ($c === 'N\Late') { eval('namespace N; class Late { const K = 1; static function s() { return self::K; } function i() { return self::K + 1; } }'); } });
t(fn () => \N\Late::K); t(fn () => N\LATE::s()); t(fn () => (new \n\late)->i()); t(fn () => N\Late::K); t(fn () => N\Gone::K);
"#;

const EXPECTED: &str = r#"["A::priv","A::prot","A::pub"]
["A::priv","B::prot","B::pub"]
["A::priv","B::prot","B::pub"]
["B::priv","B::prot","B::pub"]
["B::priv","B::prot","B::pub"]
Error: Call to private method A::priv() from scope B
[Constant A::D is deprecated]
["A::P","A::Q",{"0":1,"x":2},"A::P!","typed","dep",3]
"A"
[Constant A::D is deprecated]
["A::P","B::Q",{"0":1,"x":2},"A::P!","typed","dep",3]
"B"
[Constant A::D is deprecated]
["A::P","B::Q",{"0":1,"x":2},"A::P!","typed","dep",3]
"C"
["B::P","A::Q","B::Q","A::Q"]
["B::P","A::Q","B::Q","A::Q"]
Error: Call to private method A::priv() from global scope
"C::priv"
Error: Call to protected method B::prot() from global scope
"B::pub"
Error: Cannot access private constant A::P
Error: Cannot access protected constant B::Q
"typed"
Error: Undefined constant A::NOPE
[Constant A::D is deprecated]
"dep"
3
[1,1,"call nope"]
"call hid"
["I::X","I::X","I::X","I::X","I::X","I::X"]
Error: Cannot access trait constant T::TC directly
"tc"
"tcU1U1"
"tcU2U2"
"1One"
"1"
"inv"
5
"p2"
Error: Call to protected method Outer::p2() from global scope
Error: Class "Missing" not found
Error: Class "Missing" not found
Error: Class "Missing" not found
"A"
Error: Call to undefined method A::none()
"B"
["A::priv","A::prot","A::pub"]
["A::priv","B::prot","B::pub"]
["A::priv","B::prot","B::pub"]
["B::priv","B::prot","B::pub"]
["B::priv","B::prot","B::pub"]
Error: Call to private method A::priv() from scope B
[Constant A::D is deprecated]
["A::P","A::Q",{"0":1,"x":2},"A::P!","typed","dep",3]
"A"
[Constant A::D is deprecated]
["A::P","B::Q",{"0":1,"x":2},"A::P!","typed","dep",3]
"B"
[Constant A::D is deprecated]
["A::P","B::Q",{"0":1,"x":2},"A::P!","typed","dep",3]
"C"
["B::P","A::Q","B::Q","A::Q"]
["B::P","A::Q","B::Q","A::Q"]
Error: Call to private method A::priv() from global scope
"C::priv"
Error: Call to protected method B::prot() from global scope
"B::pub"
Error: Cannot access private constant A::P
Error: Cannot access protected constant B::Q
"typed"
Error: Undefined constant A::NOPE
[Constant A::D is deprecated]
"dep"
3
[1,1,"call nope"]
"call hid"
["I::X","I::X","I::X","I::X","I::X","I::X"]
Error: Cannot access trait constant T::TC directly
"tc"
"tcU1U1"
"tcU2U2"
"1One"
"1"
"inv"
5
"p2"
Error: Call to protected method Outer::p2() from global scope
Error: Class "Missing" not found
Error: Class "Missing" not found
Error: Class "Missing" not found
"A"
Error: Call to undefined method A::none()
"B"
load N\Late
1
1
2
1
load N\Gone
Error: Class "N\Gone" not found
"#;

#[test]
fn first_and_later_lookups_find_what_c_finds() {
    let out = Command::new(env!("CARGO_BIN_EXE_php"))
        .args(["-n", "-r", SCRIPT])
        .output()
        .expect("run php");
    assert_eq!(String::from_utf8_lossy(&out.stdout), EXPECTED);
}
