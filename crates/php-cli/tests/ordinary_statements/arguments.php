<?php
// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// SPDX-License-Identifier: BSD-3-Clause
// Arguments sent to a function that is not known when the call is compiled: by value or by
// reference, to every kind of function, and to parameters past the 64th.
set_error_handler(function (int $level, string $message): bool {
    echo '<', str_replace(__DIR__ . '/', '', $message), '> ';
    return true;
});

/** A list of COUNT parameters or arguments, `$NAME1` on; those of $refs with `&`. */
function names(int $count, string $name, array $refs = [], int $from = 1): string
{
    return implode(', ', array_map(fn (int $i): string => (in_array($i, $refs, true) ? '&' : '') . "\$$name$i", range($from, $count)));
}

/** Runs $call with $a1.. set, and says which of them it changed. */
function changed(string $call, int $count = 70): void
{
    for ($i = 1; $i <= $count; $i++) {
        ${"a$i"} = $i;
    }
    try {
        eval($call);
    } catch (Error $e) {
        echo get_class($e), ': ', $e->getMessage(), ' ';
    }
    $out = [];
    for ($i = 1; $i <= $count; $i++) {
        if (${"a$i"} !== $i) {
            $out[] = "$i=" . json_encode(${"a$i"});
        }
    }
    echo implode(' ', $out) ?: 'none', "\n";
}

class Kinds
{
    public function __call(string $name, array $arguments): mixed
    {
        $arguments[0] = 'never seen';
        return $name . count($arguments);
    }

    public static function __callStatic(string $name, array $arguments): mixed
    {
        $arguments[0] = 'never seen';
        return $name . count($arguments);
    }
}

$body = '{ foreach (func_get_args() as $n => $v) { if (!is_int($v)) { echo "arg $n "; } } foreach (range(1, 70) as $i) { ${"p$i"} = "s$i"; } if (isset($rest)) { foreach ($rest as &$v) { $v = "rest"; } } }';
eval('function r1_63(' . names(70, 'p', [1, 63]) . ") $body");
eval('function r64(' . names(70, 'p', [64]) . ") $body");
eval('function r65(' . names(70, 'p', [65]) . ") $body");
eval('function r70(' . names(70, 'p', [70]) . ") $body");
eval('function none(' . names(70, 'p') . ") $body");
eval('function v63(' . names(62, 'p') . ", &...\$rest) $body");
eval('function v64(' . names(63, 'p') . ", &...\$rest) $body");
eval('function v67(' . names(66, 'p') . ", &...\$rest) $body");
eval('function v3(' . names(2, 'p') . ", &...\$rest) $body");
$all = names(70, 'a');
foreach (['r1_63', 'r64', 'r65', 'r70', 'none', 'v63', 'v64', 'v67', 'v3'] as $f) {
    echo $f, ': ';
    changed("\$f = '$f'; \$f($all);");
    echo $f, ', constants from 60: ';
    changed("\$f = '$f'; \$f(" . names(59, 'a') . ', ' . implode(', ', range(60, 70)) . ');');
    echo $f, ', results from 60: ';
    changed("\$f = '$f'; \$f(" . names(59, 'a') . ', ' . implode(', ', array_map(fn (int $i): string => "abs(\$a$i)", range(60, 70))) . ');');
}

// Every kind of callee, by variables, undefined ones and references.
class Methods extends Kinds
{
    public array $list = [3, 1, 2];
    public function __construct(&$x = null, $y = null) { $x = 'made'; $y = 'no'; }
    public function by_ref(&$x, $y) { $x = 'method'; $y = 'no'; }
    public static function by_static(&$x, $y) { $x = 'static'; $y = 'no'; }
    public function __invoke(&$x, $y) { $x = 'invoked'; $y = 'no'; }
    public function sort() { $sort = 'sort'; $sort($this->list); return $this->list; }
}
$function = function ($call) {
    $o = new Methods();
    $c = 'Methods';
    $m = 'by_ref';
    $closure = function (&$x, $y) { $x = 'closure'; $y = 'no'; };
    $a = 1;
    $b = 2;
    $r = &$b;
    $list = ['z' => 3, 'y' => 1];
    $text = 'a-b';
    $result = eval($call);
    echo $call, ' ', json_encode([$a, $b, $r, $list, $text, $u ?? 'unset', $w ?? 'unset', $result]), "\n";
};
foreach ([
    '$o->$m($a, $b);', '$o->$m($b, $a);', '$o->$m($u, $w);', '$o->$m($r, $r);', '$c::by_static($a, $b);', '$c::by_static($u, $w);', '$o($a, $b);', '$o($u, $b);',
    '$closure($a, $b);', '$closure($r, $w);', 'return $o->magic($a, $b);', 'return $o->magic($u, $r);', 'return $c::magic($a, $r, $w);', 'new $c($a, $b);', 'new $c($u, $w);',
    '$f = "sort"; $f($list);', '$f = "ksort"; return $f($list, $a);', '$f = "preg_match"; return $f("/(a)-(b)/", $text, $u);', '$f = "preg_match"; return [$f("/(a)/", $w, $a), $a];',
    '$f = "array_multisort"; return $f($list);', '$f = "str_replace"; return $f("a", "c", $text, $a);', '$f = [$o, "by_ref"]; $f($a, $b);', '$f = [$o, "magic"]; return $f($a, $b);',
    '$f = $o->by_ref(...); $f($a, $b);', '$f = "Methods::by_static"; $f($r, $a);', '$o->$m(y: $a, x: $b);', '$closure(...[&$a, $b]);', '$closure($list["z"], $list["q"]);', '$closure($list["new"], $a);',
    '$closure($o->list[0], $a); return $o->list;', '$closure($o->made, $a); return $o->made;', 'return $o->sort();', '$closure($GLOBALS["one"], $a); return $GLOBALS["one"];',
    '$f = "strlen"; return $f($text);', '$f = "strlen"; try { return $f($u); } catch (Error $e) { return $e->getMessage(); }', 'return (new ArrayObject([3, 1]))->uasort($closure);',
    '$x = new DateTime("2026-01-02"); return $x->format($text);', '$f = "end"; return $f($list);', '$f = "is_callable"; return [$f($c, false, $a), $a];',
] as $call) {
    try {
        $function($call);
    } catch (Error $e) {
        echo $call, ' ', get_class($e), ': ', $e->getMessage(), "\n";
    }
}
