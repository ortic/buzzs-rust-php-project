<?php
// Class loaders registered in every way a method can be.
class L {
    public function __construct(private string $tag) {}
    public function register() { spl_autoload_register($this->load(...)); }
    public function load($c) { echo "$this->tag load $c\n"; debug_print_backtrace(); if ($c === 'Made') { eval('class Made {}'); } }
    public static function st($c) { echo static::class, " st $c\n"; debug_print_backtrace(); }
    public function __invoke($c) { echo "$this->tag invoke $c\n"; debug_print_backtrace(); }
    public function __call($n, $a) { echo "$this->tag __call $n ", $a[0], "\n"; debug_print_backtrace(); }
    public static function __callStatic($n, $a) { echo "__callStatic $n ", $a[0], "\n"; }
    public function bound() { return function ($c) { echo "$this->tag bound $c\n"; debug_print_backtrace(); }; }
}
class M extends L {}
(new L('a'))->register();
spl_autoload_register(M::st(...));
spl_autoload_register(new L('inv'));
spl_autoload_register((new L('magic'))->nope(...));
spl_autoload_register(M::nope(...));
spl_autoload_register((new L('b'))->bound());
spl_autoload_register(static function (string $c) { echo "static $c\n"; });
spl_autoload_register([new M('arr'), 'load']);
for ($i = 0; $i < 2; $i++) {
    var_dump(class_exists('Nope'), class_exists('Made'));
}
foreach (spl_autoload_functions() as $f) { spl_autoload_unregister($f); }
var_dump(spl_autoload_functions());
// One that removes itself while it runs.
class Once { public $me; function load($c) { echo "once $c\n"; spl_autoload_unregister($this->me); $this->me = null; debug_print_backtrace(); echo get_class($this), "\n"; } function __destruct() { echo "~Once\n"; } }
(function () { $o = new Once; $o->me = $o->load(...); spl_autoload_register($o->me); })();
var_dump(class_exists('A1'), class_exists('A2'));
spl_autoload_register((new class { function load($c) { throw new Exception("no $c"); } })->load(...));
try { new Zed; } catch (Exception $e) { echo $e->getMessage(), "\n", preg_replace('/@anonymous[^-]*/', '@anonymous', $e->getTraceAsString()), "\n"; }
