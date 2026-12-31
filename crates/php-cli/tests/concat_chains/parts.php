<?php
// Every way three parts can be empty, long, temporary, shared or no string, twice; and what holds them afterwards.
class S { function __construct(public $s) { } function __toString(): string { return $this->s; } }
function t($s) { return $s . ''; } function n($s) { return $s; } const E = ''; 
$v = ['', 'a', 'short', 'a string of 24 bytes ...', str_repeat('x', 3000), str_repeat('y', 5000), "\xff", 7, 1.5, null, true, new S(''), new S('obj')];
$h = 0; $k = 0;
foreach ([1, 2] as $_) foreach ($v as $a) foreach ($v as $b) foreach ($v as $c) {
    $r = [$a . $b . $c, t($a) . $b . $c, $a . t($b) . $c, t($a) . t($b) . $c, n($a) . $b . $c, $a . n($b) . $c, '' . $a . $b, $a . '' . $b, $a . $b . '', '<' . $a . $b, $a . '/' . $b, $a . $b . '>', '' . $a . '', '' . $a . $b . $c . '', t($a) . $b . '' . $c, E . t($a) . $b];
    foreach ($r as $x) $h = crc32($x . $h); $k++; $s = $a . $b . $c; $s .= '!'; $h = crc32($s . $h);
    if ($k % 200 == 0) echo $k, ' ', $h, ' ', strlen($s), "\n";
}
echo $h, "\n"; echo json_encode(array_map(fn($x) => $x instanceof S ? $x->s : (is_string($x) ? strlen($x) : $x), $v)), "\n";
