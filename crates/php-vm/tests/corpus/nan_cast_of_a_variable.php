<?php
// The value wrapped by the cast is what the variable holds after the warning.
$v = NAN;
set_error_handler(function ($n, $m) { global $v; $v = "changed"; echo $m, "\n"; });
$a = (array) $v; var_dump($a);
unset($v); $v = NAN;
$o = (object) $v; var_dump($o->scalar);
function l() { $z = NAN; $q = (array) $z; $q[] = ((object) $z)->scalar; return $q; }
var_dump(l());
