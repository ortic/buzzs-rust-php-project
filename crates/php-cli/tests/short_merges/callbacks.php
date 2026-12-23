<?php
class C {
    public $log = 0;
    static function cmp($a, $b) { return $a <=> $b; }
    private static function hid($a, $b) { return $b <=> $a; }
    function inst($a, $b) { $this->log++; return $b <=> $a; }
    static function in($x) { usort($x, ['C', 'hid']); return $x; }
    static function __callStatic($n, $args) { echo "$n(", count($args), ")\n"; return 0; }
    function __destruct() { echo "gone after {$this->log}\n"; }
    static function thrower() { throw new Exception('stop'); }
    static function add(&$v, $k, $u = 0) { $v = "$k:$v:$u"; }
}
class K extends C { static function cmp($a, $b) { return $b <=> $a; } static function up($x) { usort($x, ['C', 'cmp']); return $x; } }
$x = [3, 1, 2];
usort($x, ['C', 'cmp']); echo implode($x), "\n";
usort($x, ['K', 'cmp']); echo implode($x), "\n";
usort($x, ['c', 'CMP']); echo implode($x), "\n";
echo implode(C::in($x)), implode(K::up($x)), "\n";
usort($x, ['C', 'hid']);
$o = new C; usort($x, [$o, 'inst']); echo implode($x), "\n"; unset($o);
echo "freed\n";
$e = []; $o = new C; usort($e, [$o, 'inst']); $o = null; echo "freed empty\n";
usort($e, [new C, 'inst']); echo "temporary\n";
usort($e, function () {});
try { usort($x, ['C', 'thrower']); } catch (Exception $ex) { echo $ex->getMessage(), "\n"; }
try { usort($x, ['C', 'none', 1]); } catch (TypeError $ex) { echo $ex->getMessage(), "\n"; }
try { usort($x, ['No', 'none']); } catch (TypeError $ex) { echo $ex->getMessage(), "\n"; }
try { usort($x, [1, 'none']); } catch (TypeError $ex) { echo $ex->getMessage(), "\n"; }
$w = ['a' => 1, 'b' => [2, 'c' => 3]]; 
array_walk_recursive($w, ['C', 'add'], 'u'); echo json_encode($w), "\n";
$w = [1, 2]; array_walk($w, 'C::add'); array_walk($w, ['C', 'add'], 5); echo json_encode($w), "\n";
echo json_encode(array_udiff_uassoc([3, 1, 2], [1, 1, 5], ['C', 'cmp'], ['K', 'cmp'])), "\n";
$name = 'cm'; $cb = ['C', $name . 'p'];
usort($x, $cb); $cb[1] = 'none'; usort($x, $cb);
usort($x, fn($a, $b) => (usort($GLOBALS['w'], ['K', 'cmp']) ? $a <=> $b : 0)); echo implode($x), "\n";
class R {
    static function up($m) { return strtoupper($m[0]); }
    private static function own($m) { return "<$m[0]>"; }
    function me($m) { return get_class($this) . $m[0]; }
    function __call($n, $a) { return "$n:" . count($a); }
    static function __callStatic($n, $a) { return "static $n:" . count($a); }
    static function run() { return preg_replace_callback('/b/', ['R', 'own'], 'abc'); }
    function run2() { return preg_replace_callback('/b/', ['R', 'magic'], 'abc') . call_user_func(['R', 'magic'], 1) . call_user_func_array(['R', 'me'], [['q']]); }
}
class R2 extends R { static function who() { return static::class; } function via() { return call_user_func(['R', 'me'], ['x']) . call_user_func(['R2', 'who']); } }
echo preg_replace_callback('/b/', ['R', 'up'], 'abc'), preg_replace_callback('/b/', 'R::up', 'abc'), R::run(), "\n";
echo preg_replace_callback('/b/', ['R', 'own'], 'abc'), preg_replace_callback('/b/', [new R, 'me'], 'abc'), preg_replace_callback('/b/', [new R, 'other'], 'abc'), "\n";
echo (new R)->run2(), (new R2)->via(), "\n";
echo preg_replace_callback('/b/', 'implode', 'abc'), preg_replace_callback(['/b/', '/c/'], fn($m) => $m[0] . $m[0], ['abc', 'cb'])[1], "\n";
try { preg_replace_callback('/b/', ['R', 'me'], 'abc'); echo "ok\n"; } catch (Error $e) { echo $e->getMessage(), "\n"; }
try { preg_replace_callback('/b/', ['C', 'inst'], 'abc'); } catch (Error $e) { echo $e->getMessage(), "\n"; }
try { preg_replace_callback('/b/', ['C', 'thrower'], 'abc'); } catch (Exception $e) { echo $e->getMessage(), "\n"; }
echo implode(array_map(['C', 'cmp'], [1, 2], [2, 1])), implode(array_filter([1, 0], ['R', 'zip'])), "\n";
class W {
    public $n = 0;
    function on(&$v, $k, $u = 'none') { $this->n++; $v = [$k, $v, $u, static::class, func_num_args()]; }
    function val($v, $k) { $this->n += $v; $v = 'local'; }
    static function st(&$v, $k) { $v = static::class . self::class . $k; }
    function trace(&$v, $k) { $v = array_map(fn($f) => ($f['class'] ?? '') . ($f['type'] ?? '') . $f['function'] . count($f['args'] ?? []) . ':' . ($f['line'] ?? '-'), debug_backtrace(0, 4)); }
    function count(&$v) { static $c = 0; $v = ++$c; }
    function all() { $a = [1, 2]; array_walk($a, [$this, 'on']); array_walk($a, ['parent', 'hidden']); return $a; }
    function boom(&$v) { throw new LogicException((new Exception)->getTraceAsString()); }
    function typed(int &$v, string $k) { $v++; }
    protected function hidden() {}
}
class W2 extends W { }
function plain_ref(&$v, $k) { $v .= $k; }
function plain_val($a, $b) { return $b <=> $a; }
$o = new W2; $a = ['x' => 1, 'y' => [2, 3]];
array_walk($a, [$o, 'on'], 'u'); echo json_encode($a), $o->n, "\n";
$a = ['x' => 1, 'y' => [2, 3]]; array_walk_recursive($a, [$o, 'on']); echo json_encode($a), $o->n, "\n";
$a = [1, 2]; array_walk($a, [$o, 'val']); echo json_encode($a), $o->n, "\n";
array_walk($a, ['W2', 'st']); echo json_encode($a), "\n"; array_walk($a, 'W2::st'); echo json_encode($a), "\n";
$a = [1]; array_walk($a, [$o, 'trace']); echo json_encode($a), "\n";
$a = [1]; array_walk($a, $o->trace(...)); echo json_encode($a), "\n";
$a = [1, 1, 1]; array_walk($a, [$o, 'count']); array_walk($a, [new W, 'count']); echo json_encode($a), "\n";
$a = [1, 2]; array_walk($a, 'plain_ref'); array_walk($a, 'Plain_Ref'); usort($a, 'plain_val'); echo json_encode($a), "\n";
$a = [1, 2]; try { array_walk($a, [$o, 'typed']); echo json_encode($a), "\n"; $a = ['q']; array_walk($a, [$o, 'typed']); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
try { array_walk($a, [$o, 'boom']); } catch (LogicException $e) { echo $e->getMessage(), "\n"; }
try { (new W2)->all(); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
echo json_encode(array_map([$o, 'on'], [1, 2], [3, 4])), json_encode(array_map('plain_ref', [1], [2])), "\n";
$a = [3, 1, 2]; $w = new class { public $d = -1; function cmp($a, $b) { return $this->d * ($a <=> $b); } function go(&$x) { usort($x, [$this, 'cmp']); uasort($x, array($this, 'cmp')); uksort($x, [$this, 'cmp']); } };
$w->go($a); echo json_encode($a), "\n";
$a = [1, 2]; array_walk($a, function (&$v, $k) { $v = [$v]; $v[] = &$v[0]; }); echo json_encode($a), "\n";
class Q {
    public $id;
    function __construct($id) { $this->id = $id; }
    function __destruct() { echo "~$this->id\n"; }
    function up($m) { return strtoupper(is_array($m) ? $m[0] : $m); }
    private function own($m) { return "own$m[0]"; }
    static function st($m) { return static::class; }
    function __call($n, $a) { return "$n!"; }
    function run() { return preg_replace_callback('/b/', [$this, 'own'], 'abc') . implode(array_map([$this, 'st'], [1])); }
}
echo preg_replace_callback('/b/', [new Q(1), 'up'], 'abc'), "\n";
echo preg_replace_callback('/b/', [new Q(2), 'own'], 'abc'), preg_replace_callback('/b/', [new Q(3), 'st'], 'abc'), "\n";
echo (new Q(4))->run(), "\n";
var_dump(ob_start([new Q(5), 'up'])); echo 'text'; ob_end_flush(); echo "\n";
var_dump(is_callable([new Q(6), 'up']), array_filter([], [new Q(7), 'up'])); echo "after\n";
set_error_handler([$h = new Q(8), 'up']); restore_error_handler(); unset($h); echo "handler gone\n";
$q = new Q(9); $cb = [&$q, 'up']; echo preg_replace_callback('/b/', $cb, 'abc'); $m = 'up'; $cb = [1 => &$m, 0 => $q]; echo preg_replace_callback('/b/', $cb, 'abc'), "\n"; unset($cb, $q);
echo call_user_func_array([new Q(10), 'up'], ['z']), "\n";
try { preg_replace_callback('/b/', ['Q', 'up'], 'abc'); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
spl_autoload_register(function ($c) { echo "load $c\n"; });
try { preg_replace_callback('/b/', ['Nope', 'up'], 'abc'); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
