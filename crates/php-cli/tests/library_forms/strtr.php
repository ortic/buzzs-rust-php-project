<?php
// strtr() in all its forms: of bytes, of pairs, without a change, called by its name.
function show(string $s): string { return strlen($s) . ':' . (preg_match('/^[ -~]*$/D', $s) ? $s : bin2hex($s)); }
$long = str_repeat('a-b_c/d', 40);
$subjects = ['', 'a', '-', 'ab', 'a-b', '--------', '-abcdefghijklmn-', "a\0b-\0", 'äöü-ß', "\xff-\xfe-", str_repeat('x', 31) . '-', $long];
$forms = [['-', '_'], ['-', '-'], ['-_', '+/'], ['-', ''], ['', 'x'], ['ab', 'x'], ['a', 'xyz'], ['aa', 'xy'], ['ab', 'ba'],
    ["\xc3", 'x'], ["\0", '0'], ['0', "\0"], ['-/', '--'], ['zq', 'yy'], ["\xa4", "\xb6"], ['a-z', 'A-Z']];
foreach ($subjects as $s) {
    foreach ($forms as [$from, $to]) {
        $direct = strtr($s, $from, $to);
        $framed = call_user_func('strtr', $s, $from, $to);
        $table = $from !== '' ? strtr($s, [$from => $to]) : '';
        echo strlen($s) > 100 ? md5($direct) : show($direct), $direct === $framed ? '' : ' DIFFERS', ' ', strlen($s) > 100 ? md5($table) : show($table), "\n";
    }
}
// Pairs: longest key first, never what was replaced, integers as keys, keys of one length, overlapping ones.
$pairs = [
    ['hi' => 'hello', 'hello' => 'hi', 'h' => '-', ' ' => '_'], ['a' => 'b', 'b' => 'a'], ['ab' => 'x', 'bc' => 'y', 'ca' => 'z'],
    ['abc' => '1', 'bcd' => '2', 'cd' => '3'], [1 => 'one', 12 => 'twelve', 2 => ''], ['1' => 1.5, '2' => null], ['' => 'x', 'a' => 'z'],
    ['' => 'x'], [], ['zzz' => 'y'], ['aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa' => 'long'], ['a' => 'a'], [-1 => 'minus'], ['a' => ''],
];
foreach (['hi all, I said hello', 'abcabcabcd', '1212-121', 'a', '1', ''] as $s) {
    foreach ($pairs as $p) echo show(strtr($s, $p)), ' ', show(call_user_func('strtr', $s, $p)), "\n";
}
// The string itself when nothing changes; a new one when a byte is replaced by itself.
$s = str_repeat('ab-', 5);
foreach ([['x', 'y'], ['-', '-'], ['-', '_'], ['xy', 'yx'], ['-x', '-y'], ['', ''], [['x' => 'y']], [['-' => '-']], [['xy' => 'z']], [['x' => 'y', 'yy' => 'z']]] as $a) {
    $t = strtr($s, ...$a);
    debug_zval_dump($s);
    unset($t);
}
$t = strtr($s, 'x', 'y'); $t[0] = 'Z'; echo $s, ' ', $t, "\n";
$t = strtr($s, '-', '_'); $s[0] = 'Y'; echo $s, ' ', $t, "\n";
$s = strtr($s, '-', '_'); $s .= '!'; echo $s, "\n";
