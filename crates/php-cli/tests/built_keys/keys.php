<?php
// Keys made at run time: without a hash, long, numeric-looking, references; arrays, strings, objects, nested.
class A implements ArrayAccess { function offsetExists($k): bool { echo "has($k) "; return true; } function offsetGet($k): mixed { return "$k" === '' ? null : 0; } function offsetSet($k, $v): void {} function offsetUnset($k): void {} }
$long = str_repeat('long-key-', 6);
$a = ['abc:def:ghijkl:mnop' => 1, 'null:value:for:key' => null, "zero:value:for:key" => '0', '12345678901234' => 'int', '-5' => 'neg', '1234567890123456789012' => 'big', $long . '7' => ['deep:er:key:here' => 2], '09876543210987' => 'oct', '-' => 'dash', '-abcdefghijklmnop' => 'mi'];
$r = &$a; $n = null; $s = 'a string of text'; $o = new A;
$parts = [['abc:def:', 'ghijkl:mnop'], ['null:value:', 'for:key'], ['zero:value:', 'for:key'], ['1234567', '8901234'], ['-', '5'], ['12345678901', '23456789012'], [$long, '7'], ['098765', '43210987'], ['', ''], ['missing:key:', 'nowhere:else'], ['-', ''], ['-abcdefgh', 'ijklmnop']];
foreach ($parts as [$x, $y]) {
  $k = $x . $y; $kr = $x . $y; $kref = &$kr;
  $out = [isset($a[$k]), empty($a[$k]), isset($a[$x . $y]), empty($a[$x . $y]), isset($r["$x$y"]), isset($a[$kref]), empty($r[$kref]), isset($n["$x$y"]), isset($s["$x$y"]), empty($s["$x$y"]), isset($o["$x$y"]), empty($o["$x$y"]), isset($a[$long . '7']["deep:er:$y"]), $a["$x$y"] ?? 'none'];
  if (isset($a["$x$y"])) $out[] = 'if'; if (!empty($a[$x . $y])) $out[] = 'nonempty'; else $out[] = 'else';
  $z = isset($a["$x$y"], $a[$x . $y]) && isset(((array) $a)["$x$y"]); $out[] = $z;
  echo json_encode($out), "\n"; unset($kr, $kref);
}
echo json_encode([isset($a[$long . 7]["deep:er:" . "key:here"]), isset($a["$long" . 7]['deep']), isset($GLOBALS['lo' . 'ng' . strrev('')])]), "\n";
// Array creation sizes around 7/8/9, 15/16/17, by every changed path.
function v(...$a) { $a[] = 'end'; return $a; }
foreach ([0, 1, 7, 8, 9, 16, 17, 40] as $n) {
  $l = $n ? range(1, $n) : []; $m = []; foreach ($l as $i) $m["k$i"] = "v$i";
  $x = v(...$l); $y = v(...array_values($m)); $k = array_keys($m); $k[] = 'z'; $g = $m; for ($i = 0; $i < $n; $i++) $g["n$i"] = $i; foreach (range(0, $n) as $i) unset($g["k$i"]);
  $g['last'] = 1; echo $n, ' ', md5(serialize([$x, $y, $k, $g, array_keys($l), isset($g['n3']), isset($g['nope'])])), ' ', count($x), count($k), count($g), "\n";
}
