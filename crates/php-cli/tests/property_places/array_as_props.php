<?php
// `ArrayObject::ARRAY_AS_PROPS`: a name the object has no property of is an element of the storage, also where an operation asks for
// the place (`spl_array_get_property_ptr_ptr()`): by reference, `[] =`, `['k'] =`, `++`, `.=`, a list, a by-reference argument.
// (`array_as_props.php all`: every class and value, also with the handler that throws.)
// Rows: what the error handler does, operation, class. Cells: name (what was there): messages, result, storage after without [7 => 1] | own properties after.
class Declares extends ArrayObject { public $decl = [1]; private $hidden = 1; }
class Gets extends ArrayObject { function offsetGet($k): mixed { echo 'G'; return parent::offsetGet($k); } }
class GetsRef extends ArrayObject { public static $place = [2]; function &offsetGet($k): mixed { echo 'G'; return self::$place; } }
class Sets extends ArrayObject { function offsetSet($k, $v): void { echo 'S'; parent::offsetSet($k, $v); } }
class Magic extends ArrayObject { function __get($n) { echo 'get'; return 1; } function __set($n, $v) { echo 'set'; } function __isset($n) { echo 'isset'; return true; } function __unset($n) { echo 'unset'; } }
class Holds { public $there; public $decl = 3; protected $hidden = 4; }
$ops = [
    'read' => 'return $o->$n;', 'write' => 'return $o->$n = 8;', 'isset' => 'return isset($o->$n);', 'empty' => 'return empty($o->$n);', 'unset' => 'unset($o->$n); return 1;', 'coal' => 'return $o->$n ??= 6;',
    'pre' => 'return ++$o->$n;', 'post' => 'return $o->$n--;', 'cat' => 'return $o->$n .= 7;', 'add' => 'return $o->$n += 5;', 'union' => 'return $o->$n += [7, 8];',
    'ref' => '$x = &$o->$n; $x = 9; return $x;', 'refto' => '$x = 2; $o->$n = &$x; $x = 9; return $o->$n;', 'refprop' => '$o->$n = &$o->other; $o->other = 9; return $o->$n;',
    'append' => 'return $o->$n[] = 1;', 'dim' => 'return $o->$n["k"] = 1;', 'deep' => 'return $o->$n["k"]["j"] = 1;', 'dimcat' => 'return $o->$n["k"] .= "d";', 'diminc' => 'return $o->$n["k"]++;',
    'dimref' => '$x = &$o->$n["k"]; $x = 9; return 1;', 'dimrefto' => '$x = 2; $o->$n["k"] = &$x; $x = 9; return 1;', 'dimread' => 'return $o->$n[0];', 'dimunset' => 'unset($o->$n[0]); return 1;', 'dimisset' => 'return isset($o->$n[0]);',
    'prop' => 'return $o->$n->q = 1;', 'each' => 'foreach ($o->$n as &$v) { $v = 5; } return 1;', 'list' => '[$o->$n] = [5]; return 1;', 'listref' => '$a = [5]; [&$o->$n] = $a; $o->$n = 6; return $a;',
    'arg' => 'return (function (&$p) { $p = 4; return $p; })($o->$n);', 'push' => 'return array_push($o->$n, 3);', 'sort' => 'return sort($o->$n);', 'global' => '$GLOBALS["g"] = 1; foreach ([1, 2] as $o->$n) { } return $o->$n;',
    'fixref' => '$x = &$o->there; $x = 9; return $x;', 'fixrefto' => '$x = 2; $o->absent = &$x; $x = 9; return $o->absent;', 'fixappend' => 'return $o->absent[] = 1;', 'fixinc' => 'return ++$o->absent;', 'fixcat' => 'return $o->there .= "c";',
];
$made = [
    'ArrayObject' => fn($a) => new ArrayObject($a, 2), 'ArrayIterator' => fn($a) => new ArrayIterator($a, 2), 'Declares' => fn($a) => new Declares($a, 2), 'Gets' => fn($a) => new Gets($a, 2), 'GetsRef' => fn($a) => new GetsRef($a, 2),
    'Sets' => fn($a) => new Sets($a, 2), 'Magic' => fn($a) => new Magic($a, 2), 'wraps' => fn($a) => new ArrayObject(new ArrayObject($a), 2),
    'holds' => function ($a) { $h = new Holds; foreach ($a as $k => $v) { $h->$k = $v; } return new ArrayObject($h, 2); },
    'plain' => fn($a) => new ArrayObject($a),
];
$all = isset($argv[1]); $values = $all ? ['null', '3', '"s"', '[1]', '{"q":2}', 'reference'] : ['null', '"s"', '[1]', 'reference'];
foreach (['shows', 'throws'] as $how) {
    set_error_handler(function ($no, $message) use ($how) {
        echo "<$message>";
        if ($how === 'throws') { throw new Exception('thrown'); }
        return true;
    });
    foreach ($ops as $op => $code) {
        $f = eval("return function (\$o, \$n) { $code };");
        foreach ($made as $c => $make) {
            if (!$all && in_array($c, $how === 'shows' ? ['ArrayIterator', 'wraps', 'plain'] : ['ArrayIterator', 'Declares', 'GetsRef', 'Magic', 'wraps', 'holds', 'plain'])) { continue; }
            if ($c === 'holds' && ($op === 'isset' || $op === 'empty')) { continue; } // (C asks its table's INDIRECT, not the property.)
            echo "$how $op $c";
            $fixed = str_starts_with($op, 'fix');
            foreach ($fixed ? ['there'] : ['there', 'absent', 'decl', 'hidden', '7'] as $n) {
                foreach ($n === 'there' ? $values : ['3'] as $value) {
                    $r = [1];
                    if ($value === 'reference') { $a = ['there' => &$r, 7 => 1]; } else { $a = ['there' => json_decode($value, $value[0] === '['), 7 => 1]; }
                    $level = error_reporting(0); set_error_handler(null); $o = $make($a); restore_error_handler(); error_reporting($level); unset($a); GetsRef::$place = [2];
                    echo " $n($value):";
                    try { echo json_encode($f($o, $n)); } catch (Throwable $e) { echo '!', $e->getMessage(), $e->getPrevious() ? '^' : ''; }
                    $s = (array) $o->getArrayCopy(); if (($s[7] ?? 0) === 1) { unset($s[7]); }
                    echo '=', json_encode(array_combine(array_map(fn($k) => str_replace("\0", '~', (string) $k), array_keys($s)), $s) ?: []);
                    if ($own = array_values(get_object_vars($o))) { echo '|', json_encode($own); }
                    if ($value === 'reference') { echo '&', json_encode($r); }
                    if ($c === 'GetsRef') { echo '@', json_encode(GetsRef::$place); }
                }
            }
            echo "\n";
        }
    }
}
// While it sorts nothing of the storage may be asked for its place.
$o = new ArrayObject([3, 'x' => 2, 'y' => [1]], 2);
restore_error_handler();
$o->uasort(function ($a, $b) use ($o) {
    static $said = 0;
    if ($said++) { return 0; }
    foreach (['$x = &$o->x;', '$o->new = &$said;', '$o->y[] = 1;', '++$o->x;', '$o->x .= 1;', 'unset($o->x);', '$o->x = 1;'] as $code) {
        try { eval($code); echo "$code done\n"; } catch (Error $e) { echo $code, ' ', $e->getMessage(), "\n"; }
    }
    return 0;
});
echo json_encode($o->getArrayCopy()), "\n";
