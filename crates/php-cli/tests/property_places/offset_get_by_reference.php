<?php
// `function &offsetGet()`: a fetch that writes goes on in the reference it returns (`zend_fetch_dimension_address()`,
// `spl_array_read_dimension_ex()`), what it returns by value has no effect and says so.
trait Place { public $place = [2]; public $calls = ''; function &offsetGet($k): mixed { $this->calls .= 'G'; return $this->place; } }
trait Copy { public $place = [2]; public $calls = ''; function offsetGet($k): mixed { $this->calls .= 'G'; return $this->place; } }
trait Fresh { public $place = [2]; public $calls = ''; function &offsetGet($k): mixed { $this->calls .= 'G'; $v = [3]; return $v; } }
$code = ''; $classes = [];
foreach (['ArrayObject', 'ArrayIterator', 'SplFixedArray', 'SplObjectStorage', 'SplDoublyLinkedList', 'Own'] as $base) {
    foreach (['Place', 'Copy', 'Fresh'] as $t) { $code .= "class $base$t extends $base { use $t; } "; $classes[] = "$base$t"; }
}
class Own implements ArrayAccess { function offsetGet($k): mixed { return 0; } function offsetSet($k, $v): void { echo 's'; } function offsetExists($k): bool { return true; } function offsetUnset($k): void { } }
eval($code);
set_error_handler(function ($no, $m) { echo "<$m>"; return true; });
$ops = ['append' => '$o[$k][] = 1;', 'dim' => '$o[$k]["k"] = 1;', 'deep' => '$o[$k]["k"]["j"] = 1;', 'cat' => '$o[$k]["k"] .= "d";', 'inc' => '$o[$k][0]++;', 'ref' => '$x = &$o[$k]; $x = 9;', 'dimref' => '$x = &$o[$k]["k"]; $x = 9;',
    'refto' => '$x = 2; $o[$k] = &$x;', 'dimrefto' => '$x = 2; $o[$k]["k"] = &$x; $x = 9;', 'unset' => 'unset($o[$k][0]);', 'each' => 'foreach ($o[$k] as &$v) { $v = 5; }', 'prop' => '$o[$k]->q = 1;',
    'arg' => '(function (&$p) { $p = 4; })($o[$k]);', 'push' => 'array_push($o[$k], 3);', 'self' => '$o[$k] .= "x";', 'selfinc' => '$o[$k]++;', 'read' => 'echo json_encode($o[$k]);', 'null' => '$o[][] = 1;'];
foreach ($ops as $op => $text) {
    $f = eval("return function (\$o, \$k) { $text };");
    foreach ($classes as $c) {
        $level = error_reporting(0);
        $o = $c === "SplFixedArray" . substr($c, 13) ? new $c(2) : new $c; $k = str_starts_with($c, 'SplObjectStorage') ? $o : 1;
        error_reporting($level);
        echo "$op $c: ";
        try { $f($o, $k); } catch (Throwable $e) { echo '!', $e->getMessage(); }
        echo ' ', $o->calls, ' ', json_encode($o->place), "\n";
    }
}
// A native `offsetGet()`: what `$o[$k] = &$x` finds, and where the operation goes on when the handler throws at the missing key.
echo "\n";
$level = error_reporting(0); $so = new SplObjectStorage; $key = new stdClass; $so[$key] = 5; $so[$so] = $key; error_reporting($level);
$fixed = new SplFixedArray(3); $fixed[1] = new stdClass; $fixed[2] = [1];
$list = new SplDoublyLinkedList; $list[] = 1;
foreach (['fixed' => [0, 1, 2, 5, 'x', null], 'so' => [$key, $so, new Own, 1], 'list' => [0, 5], 'ao' => [0, 'x', [], null]] as $name => $keys) {
    foreach ($keys as $k) {
        foreach (['$o[$k] = &$x;', '$o[] = &$x;', '$y = &$o[$k]; $y = 3;', '$o[$k][] = 4;'] as $text) {
            $o = $name === 'ao' ? new ArrayObject([1]) : clone $$name; $x = 2;
            echo "$name ", is_object($k) ? get_class($k) : json_encode($k), " $text ";
            try { eval($text); } catch (Throwable $e) { echo '!', $e->getMessage(); }
            echo ' ', json_encode($o instanceof SplObjectStorage ? ($o->offsetExists($key) ? $o[$key] : '-') : $o), "\n";
        }
    }
}
class Reads extends ArrayObject { function offsetGet($k): mixed { echo 'G'; return parent::offsetGet($k); } }
trait Throws { function offsetGet($k): mixed { echo 'G'; throw new Exception('own'); } }
$level = error_reporting(0); eval('class ReadsFixed extends SplFixedArray { use Throws; } class ReadsStorage extends SplObjectStorage { use Throws; } class ReadsList extends SplDoublyLinkedList { use Throws; } class ReadsObject extends ArrayObject { use Throws; } class ReadsOwn extends Own { use Throws; }'); error_reporting($level);
foreach (['handler', 'none'] as $how) {
    set_error_handler($how === 'none' ? null : function ($no, $m) { echo "<$m>"; throw new Exception('t'); });
    if ($how === 'none') { ini_set('html_errors', 0); ob_start(fn($b) => preg_replace('~ in /.* on line \d+~', '', $b)); }
    foreach (['$o["k"]++', '$o["k"] .= 7', '++$o["k"]', '$o["k"]["j"] = 1', '$o["k"]["j"]++', '$x = &$o["k"]', '$o["k"] = &$x', '$o->k["j"]++', '$o->k["j"] .= 1', '$o->k--', '$o->k++', '$o->k .= 7', '$o->k += []', '$x = $o->k++', '$x = ($o->k += 5)', '$x = &$o->k', '$o[1][] = 2', 'unset($o[1][2])'] as $code) {
        foreach (['ArrayObject', 'Reads', 'ReadsFixed', 'ReadsStorage', 'ReadsList', 'ReadsObject', 'ReadsOwn'] as $class) {
            if (strlen($class) > 5 && $class !== 'ArrayObject') { if (!str_contains($code, '[1]')) { continue; } $o = $class === 'ReadsFixed' ? new $class(2) : new $class; } else { $o = new $class([], 2); }
            $x = 'none'; echo "$how $code $class: ";
            try { eval("$code;"); echo 'ok'; } catch (Throwable $e) { echo '!', $e->getMessage(), $e->getPrevious() ? '^' : ''; }
            echo ' ', json_encode($o), json_encode($x), "\n";
        }
    }
}
