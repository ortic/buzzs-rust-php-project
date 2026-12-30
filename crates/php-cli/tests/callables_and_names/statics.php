<?php
// Static calls by a computed name, and those __callStatic() answers.
set_error_handler(function ($n, $m) { echo "  [$m]\n"; return true; });
function t($f) { try { echo '  ', json_encode($f()), "\n"; } catch (Throwable $e) { echo '  ', get_class($e), ': ', $e->getMessage(), "\n"; } }
class Facade { static function __callStatic($n, $a) { return [static::class, self::class, $n, $a]; } static function real($x = 'd', ...$r) { return ['real', static::class, $x, $r]; } private static function hidden() { return 'hidden ' . static::class; } protected static function kin() { return 'kin ' . static::class; }
  function inst() { return isset($this); } static function in($n) { return [self::$n(1), static::$n(2), static::noSuch(3), self::noSuch()]; } function on($n) { return [self::$n(1), static::$n(2), self::noSuch(3)]; } #[Deprecated] static function old() { return 'old'; } static function &ref(&$x) { $x++; return $x; } static function gen($n) { yield static::class; yield $n; } }
class Cache extends Facade { static function up($n) { return [parent::$n(1), parent::nope(2)]; } }
class Both extends Facade { function __call($n, $a) { return ['call', static::class, $n, $a]; } function via() { return [Facade::nope(1), self::nope(2), Both::nope(3), Cache::nope(4), parent::nope(5)]; } }
class Plain { static function a() { return 'a'; } private static function p() { return 'p'; } function i() { return 'i'; } static function self($n) { return self::$n(); } }
abstract class Abs { abstract static function todo(); static function ok() { return static::class; } } trait Tr { static function tr() { return static::class; } static function __callStatic($n, $a) { return "tr $n"; } }
class One { static function __callStatic($n, $a) { return debug_backtrace()[0]['class'] . '::' . debug_backtrace()[0]['function'] . ' ' . $n; } }
foreach ([1, 2] as $round) {
  foreach (['Facade', 'Cache', 'cache', new Cache, 'Both', 'Plain', 'Abs', 'Tr', 'Missing'] as $c) { foreach (['real', 'REAL', 'hidden', 'kin', 'inst', 'old', 'nope', 'Nope', "nu\0l", '', 'a', 'todo', 'ok', 'tr', '__callStatic'] as $m) { echo is_string($c) ? $c : 'object', ' ', json_encode($m), "\n"; t(fn() => $c::$m('x', 'y')); } }
  t(fn() => Cache::nope(1, 2)); t(fn() => Cache::Nope(...['k' => 1])); t(fn() => Cache::nope(x: 1)); t(fn() => Cache::in('real')); t(fn() => Cache::in('kin')); t(fn() => Cache::in('hidden')); t(fn() => (new Cache)->on('real')); t(fn() => (new Both)->on('nope')); t(fn() => (new Both)->via());
  t(fn() => Cache::up('real')); t(fn() => Cache::up('kin')); t(fn() => Cache::up('gone')); t(fn() => Plain::self('p')); t(fn() => Plain::self('i')); t(fn() => Plain::zip()); t(fn() => One::here()); t(fn() => Tr::x());
  $x = 1; $r = 'ref'; t(function () use (&$x, $r) { $y = &Facade::$r($x); $y++; return $x; }); $g = 'gen'; t(fn() => iterator_to_array(Cache::$g(5))); $o = 'old'; t(fn() => Cache::$o()); $bad = 5; t(fn() => Cache::$bad()); t(fn() => Cache::$undefined()); $rn = 'real'; $rr = &$rn; t(fn() => Cache::$rr());
  t(fn() => Cache::{'re' . 'al'}(1, 2, 3)); t(fn() => (function () { return [static::nope(), self::nope()]; })->bindTo(null, 'Cache')()); t(fn() => (function () { return [static::nope(), self::nope()]; })->bindTo(new Both, 'Both')()); t(fn() => Cache::nope(...)(1)); t(fn() => Cache::$rn(...)(1)); }
