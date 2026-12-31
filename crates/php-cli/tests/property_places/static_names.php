<?php
// An operation that reads and writes `$o->name` where a static property has the name: `get_property_ptr_ptr()` says so once,
// makes a missing property before it warns of it, and the operation goes on in the object's table.
// Rows: operation, scope, what the error handler does. Cells: class, name, was it there: messages (N notice, D deprecated, W undefined
// property, others), result, the property after.
class Plain { function bind($n) { $this->$n = &$GLOBALS['r']; return 0; } private static $ps = 1; protected static $qs = 1; public static $us = 1; }
class PlainChild extends Plain { protected static $qs = 2; }
class Gets extends Plain { function __get($n) { if ($GLOBALS['quiet']) { return $this->bind($n); } echo 'g'; return 5; } }
class Sets extends Plain { function __unset($n) { echo 'u'; } function __set($n, $v) { if ($GLOBALS['quiet']) { $this->$n = $v; return; } echo 's', json_encode($v); } }
class Both extends Plain { function __get($n) { if ($GLOBALS['quiet']) { return $this->bind($n); } echo 'g'; return 5; } function __unset($n) { echo 'u'; } function __set($n, $v) { if ($GLOBALS['quiet']) { $this->$n = $v; return; } echo 's', json_encode($v); } }
class Inside extends Plain { function __get($n) { if ($GLOBALS['quiet']) { return $this->bind($n); } echo 'g'; $this->$n .= 'in'; return $this->$n; } }
const NAMES = ['ps', 'qs', 'us', 'dy'];
$ops = ['pre' => 'return ++$o->$n;', 'post' => 'return $o->$n--;', 'catres' => 'return $o->$n .= 7;', 'add' => 'return $o->$n += 5;', 'read' => 'return $o->$n;', 'write' => 'return $o->$n = 8;',
    'ref' => '$x = &$o->$n; $x = 9; return 1;', 'unset' => 'unset($o->$n); return 1;', 'fixwrite' => '$o->us = 8; return 1;', 'coal' => 'return $o->$n ??= 6;', 'arr' => 'return $o->$n += [7];', 'dim' => 'return $o->$n["k"] .= "d";', 'diminc' => 'return $o->$n["k"]++;', 'fixcat' => '$o->us .= "c"; return $o->us;', 'fixinc' => 'return ++$o->us;', 'fixps' => 'return $o->ps .= "p";'];
function handler($how) {
    return function ($no, $message) use ($how) {
        global $quiet, $o, $n;
        if ($quiet) { return true; }
        echo str_starts_with($message, 'Accessing static') ? 'N' : (str_starts_with($message, 'Creation of') ? 'D' : (str_starts_with($message, 'Undefined prop') ? 'W' : "<$message>"));
        if ($how === 'throws') { throw new Exception('thrown'); }
        if ($how === 'sets') { $quiet = true; $level = error_reporting(0); $GLOBALS['put']($o, $n); error_reporting($level); $quiet = false; }
        return true;
    };
}
$put = function ($o, $n) { (fn() => $this->$n = 40)->call($o); };
foreach (['shows', 'throws', 'sets'] as $how) {
    set_error_handler(handler($how));
    foreach ($ops as $op => $code) {
        foreach ([null, 'Plain'] as $scope) {
            $f = Closure::bind(eval("return function (\$o, \$n) { $code };"), null, $scope);
            echo "$how $op ", $scope ?? 'outside', "\n";
            foreach (['Plain', 'PlainChild', 'Gets', 'Sets', 'Both', 'Inside'] as $c) {
                echo " $c";
                foreach (str_starts_with($op, 'fix') ? ['us'] : NAMES as $n) {
                    foreach ([null, 3, 'reference'] as $there) {
                        $o = new $c; $quiet = true;
                        if ($there) {
                            $r = 3;
                            (function () use ($n, $there) {
                                if ($there === 3) { $this->$n = 3; } elseif (method_exists($this, '__get')) { $x = $this->$n; } else { $this->$n = &$GLOBALS['r']; }
                            })->call($o);
                        }
                        $quiet = false;
                        echo " $n:";
                        try { echo json_encode($f($o, $n)); } catch (Throwable $e) { echo $e instanceof Exception ? '!' : '!' . substr($e->getMessage(), 0, 24), $e->getPrevious() ? '^' : ''; }
                        $quiet = true;
                        echo '=', json_encode(((array) $o)[$n] ?? '-');
                        if ($there === 'reference') { echo '&', $r; }
                    }
                }
                echo "\n";
            }
        }
    }
}
