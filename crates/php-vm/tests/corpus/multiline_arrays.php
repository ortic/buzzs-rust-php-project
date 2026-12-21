<?php
set_error_handler(function ($no, $msg, $f, $l) { echo "$msg @$l\n"; return true; });
function f($n) {
$a = [
  $n,
  $u1 =>
   $u2,
  $u3
    + 1,
  ...
    $n ? [
      $u4] : [],
  'k' =>
    $u5];
$b = [
  1,
  &$n
    [$u6],
  'x' => [
     $u7,
     8
  ],
  $u8
];
[
 $x, $y
] = [
  $u9,
  $u10,
];
echo implode(',', [
   'a',
   $u11,
 ]), $u12;
return [
  $u13,
  1
 ];
}
f([]);
