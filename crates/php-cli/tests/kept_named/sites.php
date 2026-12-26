<?php
// The sites: `new Name`, `Name::m()`, `self::`, `parent::`, `static::`.
class Base {
    protected static function prot() { return 'base-prot'; }
    public static function make() { return new static; }
    public static function who() { return static::class . '/' . self::name() . '/' . static::name(); }
    public static function name() { return 'base'; }
    public function inst() { return 'inst ' . get_class($this); }
    private static function own() { return 'base-own'; }
    public static function owns() { return self::own() . ' ' . Base::own(); }
}
class Site extends Base {
    public static function viaParent() { return parent::prot() . ' ' . parent::who() . ' ' . Base::prot() . ' ' . Base::who(); }
    public static function viaSelf() { return self::priv() . ' ' . static::name() . ' ' . Site::priv(); }
    private static function priv() { return 'site-priv ' . static::class; }
    public function up() { return parent::inst() . ' ' . Base::inst() . ' ' . self::inst(); }
    public static function made() { return get_class(new Base) . ' ' . get_class(new ArrayObject([1])) . ' ' . get_class(Base::make()) . ' ' . get_class(static::make()) . ' ' . get_class(new self); }
}
class SubSite extends Site { public static function name() { return 'sub'; } }
function said(callable $f) {
    try { return $f(); }
    catch (Error $e) { return get_class($e) . ': ' . $e->getMessage() . ' in ' . basename($e->getFile()) . ':' . $e->getLine(); }
}
function things() { $o = new Thing(5); return get_class($o) . ' ' . $o->show(); }
function twice() { $r = ''; for ($i = 0; $i < 3; $i++) { $r .= get_class(new Thing($i)) . ' ' . Thing::st($i) . '; '; } return $r; }
function gone() { return Thing::gone(1) . ' ' . Thing::gone(2); }
function hidden() { return Thing::hidden(); }
function instance() { return Thing::show(); }
function dated() { $d = Stamp::createFromFormat('!Y-m-d', '2020-01-02'); return get_class($d) . ' ' . $d->format('Y-m'); }
function abstracts() { return get_class(new Abs) . ' ' . Abs::st(1); }
function defaults(int $a = 1, ?string $b = null, $c = [1], float $d = 2, int|string $e = 'x') { return json_encode([$a, $b, $c, $d, $e]); }
class Caller extends Base {
    public function call() { return Thing::show() . ' ' . $this->inner(); }
    private function inner() { return said(fn () => Thing::hidden()) . ' ' . said(fn () => static::prot()); }
}
