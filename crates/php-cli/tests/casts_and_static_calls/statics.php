<?php
// Every call below runs twice: the site's first call and the one after it.
abstract class A {
  public static function who() { return static::class . '/' . self::class; }
  protected static function prot() { return 'prot ' . static::class; }
  private static function priv() { return 'priv A ' . static::class; }
  public function inst() { return 'inst ' . get_class($this) . ' ' . static::class; }
  private function privInst() { return 'privInst A'; }
  abstract static function abs();
  static function viaSelf() { return [self::who(), static::who(), self::prot(), self::priv(), A::who(), A::prot(), B::who()]; }
  function viaThis() { return [self::inst(), A::inst(), static::inst(), self::who(), static::who(), A::who(), self::privInst(), B::who()]; }
  static function callAbs() { return self::abs(); }
}
class B extends A {
  static function abs() { return 'abs B'; }
  static function up() { return [parent::who(), parent::prot(), parent::viaSelf()]; }
  function upThis() { return [parent::inst(), parent::who(), A::inst(), parent::viaThis()]; }
  static function hidden() { return parent::priv(); }
  function other() { return C::inst(); }
  static function noThis() { return self::inst(); }
}
class C extends B { static function who() { return 'C who ' . parent::who(); } function inst() { return 'C ' . parent::inst(); } }
class M { function __call($n, $a) { return "call $n"; } static function __callStatic($n, $a) { return "static $n"; } private static function p() { return 'p'; }
  function t() { return [self::nope(), M::p(), static::Gone(1), M::real()]; } private function real() { return 'real'; } static function s() { return [self::nope(), self::p()]; } }
class N extends M { function u() { return [self::p(), parent::p(), M::real()]; } static function v() { return [self::p(), parent::nope()]; } }
trait T { static function ts() { return static::class . ' ' . self::class; } static function deep() { return self::ts() . static::ts(); } }
class UT { use T; } class UT2 extends UT { }
class Pr { protected static function x() { return 'x'; } protected function y() { return 'y'; } } class Ps extends Pr { static function z() { return [Pr::x(), parent::x(), self::x()]; } function w() { return [Pr::y(), parent::y()]; } } class Pq extends Pr { static function q() { return Ps::x(); } }
class Dep { #[Deprecated] static function old() { return 'old'; } static function ref(&$x) { $x++; } static function many(...$a) { return count($a); } static function named($a, $b = 2) { return "$a-$b"; } static function gen() { yield static::class; } }
$do = [
 fn() => A::who(), fn() => B::who(), fn() => c::WHO(), fn() => B::viaSelf(), fn() => C::viaSelf(), fn() => B::up(), fn() => C::up(),
 fn() => (new B)->viaThis(), fn() => (new C)->viaThis(), fn() => (new B)->upThis(), fn() => (new C)->upThis(), fn() => (new C)->other(), fn() => (new B)->other(),
 fn() => A::abs(), fn() => A::callAbs(), fn() => B::callAbs(), fn() => B::hidden(), fn() => B::noThis(), fn() => B::inst(), fn() => B::prot(), fn() => A::priv(), fn() => B::nothing(), fn() => Nowhere::f(),
 fn() => (new M)->t(), fn() => M::s(), fn() => M::p(), fn() => (new N)->u(), fn() => N::v(), fn() => N::s(), fn() => T::ts(), fn() => UT::deep(), fn() => UT2::deep(),
 fn() => Ps::z(), fn() => (new Ps)->w(), fn() => Pq::q(), fn() => Dep::old(), function () { $i = 1; Dep::ref($i); return $i; }, fn() => Dep::many(1, 2, 3), fn() => Dep::many(), fn() => Dep::named(b: 1, a: 5), fn() => Dep::named(), fn() => iterator_to_array(Dep::gen()),
 function () { $c = 'B'; return [$c::who(), $c::{'viaSelf'}(), (new C)::who()]; }, function () { $m = 'who'; return [B::$m(), B::{'wh' . 'o'}()]; },
];
foreach ($do as $i => $f) for ($k = 0; $k < 2; $k++) { try { echo $i, ' ', json_encode($f()), "\n"; } catch (Error $e) { echo $i, ' ', get_class($e), ': ', $e->getMessage(), ' ', $e->getLine(), "\n"; } }
$f = function () { return [self::who(), static::who(), self::priv()]; };
foreach ([Closure::bind($f, null, A::class), Closure::bind($f, null, B::class), Closure::bind($f, new C, A::class), Closure::bind(fn() => [self::who(), parent::who()], new C, B::class)] as $g) for ($k = 0; $k < 2; $k++) { try { echo json_encode($g()), "\n"; } catch (Error $e) { echo $e->getMessage(), "\n"; } }
foreach ([new B, new C, new B] as $o) echo json_encode($o->viaThis()), json_encode($o::viaSelf()), "\n";
spl_autoload_register(function ($n) { echo "load $n\n"; if ($n === 'Late') { eval('class Late extends B { static function me() { return parent::who(); } }'); } });
for ($k = 0; $k < 2; $k++) echo Late::me(), ' ', Late::who(), "\n";
class Arr implements IteratorAggregate { function getIterator(): Iterator { return DateTime::createFromFormat('Y', '2020') ? new ArrayIterator([ReflectionClass::class]) : null; } } foreach (new Arr as $v) echo $v, "\n";
class Ex extends Exception { function __construct($m) { parent::__construct("[$m]"); } function s() { return parent::getMessage() . Exception::getLine(); } } echo (new Ex('m'))->s(), "\n";
