<?php
class Thing extends Base {
    public $v;
    function __construct($v = 0) { $this->v = "l$v"; }
    function show() { return 'loaded ' . (isset($this) ? get_class($this) . (property_exists($this, 'v') ? $this->v : '') : '-'); }
    static function st($n) { return "stl-$n " . static::class . ' ' . self::prot(); }
    static function gone($n) { return "gonel $n"; }
    protected static function hidden() { return 'hl ' . static::class; }
}
