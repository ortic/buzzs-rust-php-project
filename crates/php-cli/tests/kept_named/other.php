<?php
class Other {
    function __construct(public $v = 0) {}
    function show() { return "other $this->v"; }
    static function st($n) { return "sto-$n " . static::class; }
    static function __callStatic($m, $a) { return "magic $m " . implode(',', $a); }
}
class_alias('Other', 'Thing');
