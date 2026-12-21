<?php
class D { public $a=1; public $b=2; protected $h=9; function __construct(public $n) {} function __destruct() { echo "~{$this->n}\n"; } }
function f() {
 foreach ([null, 5, 'str', [7,8,'k'=>9], new D('o')] as $i => $new) {
  $a = new D("p$i"); $c=0; foreach ($a as $k => &$w) { if ($c++ == 1) { $a = $new; } echo "b$k\n"; if ($c > 8) break; } unset($w); echo "after\n"; var_dump($a);
  $a = [1,2,3]; $c=0; foreach ($a as $k => &$w) { if ($c++ == 1) { $a = $new; } echo "b$k\n"; if ($c > 8) break; } unset($w); echo "after\n"; var_dump($a);
 }
 $a = [1,2,3]; foreach ($a as $k => &$w) { if (is_array($a)) $a = (object)['x'=>1,'y'=>2]; elseif ($k=='x') $a = [5,6]; echo "$k\n"; if ($c++>14) break; } 
}
f();
