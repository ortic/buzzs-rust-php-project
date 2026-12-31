<?php
// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// SPDX-License-Identifier: BSD-3-Clause
//
// Calls whose function is only known at run time: named by a string or an array, given by
// a closure or an object, with their arguments in an array. In no namespace, as many
// programs are: only there (or written `\call_user_func`) are call_user_func(),
// call_user_func_array(), func_get_args() and the like operations of the interpreter; in
// a namespace, as the rest of this program is, they are functions like any other. Written
// from the manual's page on callables.

/** Units and what turns a number of one into the next: an object, a class and functions to name. */
class Units
{
    public function __construct(private float $factor = 2.0, public array $log = [])
    {
    }

    public function scale(float|int $number, float|int $plus = 0): float
    {
        return $number * $this->factor + $plus;
    }

    public function compare(array $a, array $b): int
    {
        return $a['size'] <=> $b['size'] ?: strcmp($a['name'], $b['name']);
    }

    public static function half(float|int $number): float
    {
        return $number / 2;
    }

    public static function byName(array $a, array $b): int
    {
        return strcmp($a['name'], $b['name']);
    }

    public function __invoke(mixed $x): string
    {
        return "<$x>";
    }

    public function __call(string $name, array $arguments): string
    {
        return $name . count($arguments);
    }

    public static function __callStatic(string $name, array $arguments): string
    {
        return $name . '/' . count($arguments);
    }
}

function calls_sum(int|float ...$numbers): int|float
{
    $sum = 0;
    foreach ($numbers as $number) {
        $sum += $number;
    }
    return $sum;
}

function calls_given()
{
    return func_num_args() . ':' . implode(',', func_get_args()) . (func_num_args() > 1 ? func_get_arg(1) : '');
}

function calls_none(): int
{
    static $count = 0;
    return ++$count;
}

function calls_three($a, $b = 'b', $c = 'c'): string
{
    return "$a$b$c";
}

function calls_append(array &$list, $value): int
{
    $list[] = $value;
    return count($list);
}

function calls_by_size(array $a, array $b): int
{
    return $a['size'] - $b['size'];
}

function calls_odd($number): bool
{
    return $number % 2 === 1;
}

/** A value through a list of steps, each a callable of any kind and the arguments it gets besides. */
function calls_pipe(mixed $value, array $steps): mixed
{
    foreach ($steps as [$step, $more]) {
        if (!is_callable($step)) {
            continue;
        }
        $value = $more ? call_user_func_array($step, array_merge([$value], $more)) : call_user_func($step, $value);
    }
    return $value;
}

function calls_run(): string
{
    $units = new Units(3.0);
    $class = 'Units';
    $method = 'scale';
    $minus = function (float|int $x, float|int $y = 1) use ($units): float|int {
        return $x - $y;
    };
    $names = ['strtoupper', 'trim', 'ucfirst', 'strrev', 'calls_three', 'md5'];
    $out = [];

    for ($i = 1; $i <= 12; $i++) {
        // By name: a function of the program, one of PHP's, a method in every notation.
        foreach ($names as $name) {
            $out[$name] = $name(" ab$i ");
            $out[] = call_user_func($name, "cd$i");
            $out[] = call_user_func_array($name, ["ef$i"]);
        }
        $pair = [$units, 'scale'];
        $static = ['Units', 'half'];
        $text = 'Units::half';
        $out[] = $pair($i) + $static($i) + $text($i) + $units->$method($i, 1) + $class::half($i) + $minus($i);
        $out[] = call_user_func([$units, 'scale'], $i, 2) + call_user_func(['Units', 'half'], $i) + call_user_func('Units::half', $i) + call_user_func($minus, $i, 2);
        $out[] = call_user_func($units, $i) . call_user_func([$units, 'missing'], $i) . call_user_func(['Units', 'absent'], $i, $i) . $units->other($i);

        // The arguments in an array: a list, one with holes, with names, none, more than the function takes.
        $list = range(1, $i);
        $holes = $list;
        unset($holes[0]);
        $out[] = call_user_func_array('calls_sum', $list) + call_user_func_array('calls_sum', $holes) + calls_sum(...$list) + calls_sum(...$holes, ...$list);
        $out[] = call_user_func_array('calls_three', ['a' => $i, 'c' => 'z']) . calls_three(...['c' => 'y', 'a' => $i]) . call_user_func_array('calls_three', [$i, 'x', 'y', 'w']);
        $out[] = call_user_func_array('calls_none', []) . call_user_func('calls_none') . calls_given($i, 'g') . call_user_func_array('calls_given', [$i, 'h', $units->log ? 1 : 2]);
        $out[] = call_user_func_array([$units, 'scale'], [$i, 4]) + call_user_func_array(['Units', 'half'], [$i]) + call_user_func_array($minus, $i > 6 ? [$i] : [$i, 3]);
        $out[] = call_user_func_array([$units, 'missing'], $list) . call_user_func_array([new Units($i), '__invoke'], ['new']);
        call_user_func_array('calls_append', [&$units->log, $i]);
        $append = 'calls_append';
        $append($units->log, "n$i");

        $out[] = calls_pipe("  some text $i ", [['trim', []], ['str_replace_one', []], ['ucwords', []], ['str_pad', [20, '.']], [$units, []], ['calls_three', ['-', '!']], ['substr', [1, 12]], [strrev(...), []]]);
    }

    // Callables PHP itself calls.
    $rows = [];
    foreach (explode(' ', 'metre foot inch mile yard league chain rod furlong link hand span cubit ell pace') as $i => $name) {
        $rows["r$i"] = ['name' => $name, 'size' => ($i * 7) % 5, 'tags' => [$name[0], (string) $i]];
    }
    $sorted = [];
    foreach (['calls_by_size', 'Units::byName', ['Units', 'byName'], [$units, 'compare'], fn (array $a, array $b): int => $b['size'] <=> $a['size']] as $order) {
        $copy = $rows;
        usort($copy, $order);
        $sorted[] = implode(' ', array_column($copy, 'name'));
        $copy = $rows;
        uasort($copy, $order);
        $sorted[] = key($copy);
    }
    $keys = array_flip(array_column($rows, 'name'));
    uksort($keys, 'strcmp');
    $numbers = range(1, 25);
    $out[] = array_sum(array_map('Units::half', $numbers)) + array_sum(array_map([$units, 'scale'], $numbers)) + count(array_filter($numbers, 'calls_odd')) + array_reduce($numbers, 'max', 0);
    $out[] = implode(',', array_map('calls_three', $numbers, array_reverse($numbers))) . implode(array_map('ucfirst', array_keys($keys))) . implode(array_map($units, $numbers));
    array_walk($rows, 'calls_label', 'no. ');
    array_walk_recursive($rows, function (&$leaf, $key): void {
        $leaf = is_string($leaf) ? "$key=$leaf" : $leaf;
    });
    $out[] = preg_replace_callback('/\b[a-z]/', 'calls_capital', implode(' ', array_column($rows, 'name')));
    $out[] = implode('|', array_unique(array_map('strtolower', array_merge(...array_column($rows, 'tags')))));
    ob_start();
    ob_start('calls_loud');
    echo 'through a buffer';
    ob_end_flush();
    $out[] = ob_get_clean();
    $objects = array_map(fn (string $name): object => new $name(1.5), ['Units', 'Units']);
    $out[] = $objects[1]->scale(2) . (is_callable('Units::none') ? 'any' : 'none') . (is_callable([$units, 'scale'], true, $as) ? $as : '') . (function_exists('calls_label') ? 1 : 0);
    return implode("\n", $sorted) . "\n" . serialize($out) . count($units->log);
}

function calls_label(array &$row, string $key, string $before): void
{
    $row['name'] = $before . $row['name'];
    $row['key'] = $key;
}

function calls_loud(string $text): string
{
    return strtoupper($text);
}

function calls_capital(array $match): string
{
    return strtoupper($match[0]);
}
