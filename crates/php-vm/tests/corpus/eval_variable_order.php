<?php
// An eval() in a function takes the function's variables over in place: the
// symbol table keeps the order they were compiled in.
function f() {
    $m = 1;
    eval('$late = 1; $early = 2;');
    $early ??= 3;
    $late ??= 1;
    echo implode(',', array_keys(get_defined_vars())), "\n";
}
f();
function g() {
    $a = 1;
    eval('$new = $a; unset($a); $c = 5;');
    $b = 2;
    $c = $c ?? 0;
    $a = 3;
    echo implode(',', array_keys(get_defined_vars())), " $c\n";
    eval('echo $a, $b, $c, $new, "\n"; $b = 7;');
    echo $b, "\n";
}
g();
