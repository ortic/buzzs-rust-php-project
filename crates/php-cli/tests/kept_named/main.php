<?php
$v = (int) $_GET['v'];
spl_autoload_register(function ($c) use ($v) {
    echo "[load $c]";
    if ($c === 'Thing' && $v === 2) { require __DIR__ . '/other.php'; }
    if ($c === 'Thing' && $v === 5) { require __DIR__ . '/loaded.php'; }
});
require __DIR__ . '/sites.php';
if ($v === 1) {
    class Thing {
        public $v;
        function __construct($v = 0) { $this->v = $v; }
        function show() { return 'one ' . (isset($this) ? get_class($this) : '-'); }
        static function st($n) { return "st1-$n " . static::class; }
        static function gone($n) { return "gone1 $n"; }
        public static function hidden() { return 'h1'; }
    }
    class Stamp extends DateTime {}
    class Abs { static function st($n) { return "abs $n"; } }
} elseif ($v === 3) {
    class Thing extends Site {
        private function __construct() {}
        private static function hidden() { return 'h3'; }
        static function st($n) { return "st3-$n"; }
    }
    class Stamp { static function createFromFormat($f, $s) { return new self; } function format($f) { return "own $f"; } }
    abstract class Abs { abstract static function st($n); }
} elseif ($v === 4) {
    class Other { }
    class_alias('Site', 'Stamp');
    interface Abs { }
} else {
    class_alias($v === 2 ? 'DateTimeImmutable' : 'DateTime', 'Stamp');
    enum Abs { case A; static function st($n) { return "enum $n"; } }
}
foreach (['things', 'twice', 'gone', 'hidden', 'instance', 'dated', 'abstracts', 'defaults', 'things', 'hidden'] as $f) {
    echo "$f: ", said($f), "\n";
}
echo 'types: ', defaults('7', 5, null, 3, 1.0), ' ', said(fn () => defaults('a')), ' ', said(fn () => defaults(1, [])), "\n";
echo 'site: ', Site::viaParent(), ' | ', SubSite::viaParent(), ' | ', Site::viaSelf(), ' | ', SubSite::viaSelf(), "\n";
echo 'made: ', Site::made(), ' | ', SubSite::made(), ' | ', (new SubSite)->up(), ' | ', (new Site)->up(), "\n";
echo 'own: ', Base::owns(), ' ', SubSite::owns(), ' ', said(fn () => Base::prot()), ' ', said(fn () => Site::priv()), "\n";
echo 'caller: ', said(fn () => (new Caller)->call()), "\n";
class_alias('SubSite', 'Late' . $v % 2);
echo 'late: ', said(fn () => Late0::name()), ' ', said(fn () => get_class(new Late1)), "\n";
