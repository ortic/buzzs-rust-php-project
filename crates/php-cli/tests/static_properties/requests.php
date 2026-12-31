<?php
// One request after another in one process: each form of a write, at the same
// place in the code, starts from what the class declares.
class A { public static int $i = 1; public static float $f = 1.5; public static string $s = 'a'; public static array $l = ['k' => 1]; public static ?A $o = null; public static $u = 1; public static int $k = self::N * 2; public static array $m = [self::N => [self::N]]; public static int $none; const N = 3; public $x = 0; static function all() { return json_encode([self::$i, self::$f, self::$s, self::$l, self::$o, self::$u, self::$k, self::$m, self::$none ?? null]); } }
class B extends A { public static int $i = 10; static function sum() { return static::$i++ + parent::$i++ + self::$i + parent::$k++; } }
set_error_handler(function ($no, $m) { echo "<$m>"; return true; });
function add(&$r) { $r += 1; }
function op($n) { switch ($n) {
    case 0: A::$i++; ++A::$f; A::$u++; A::$k++; B::$i--; return B::sum();
    case 1: A::$i += 2; A::$f += 2; A::$s .= 'b'; A::$u .= 'b'; A::$k -= 1; return A::$l += [5 => 5];
    case 2: $r = &A::$i; $r++; $q = &A::$l; $q[] = 2; $z = &A::$u; $z = [1]; $k = &A::$k; $k = 9; $n = &A::$m; $n[3][] = 4; return $n;
    case 3: add(A::$i); add(A::$f); add(A::$u); add(A::$k); add(A::$l['k']); return add(A::$m[3][0]);
    case 4: A::$l['k']++; A::$l['n']['m'] = 1; A::$l[] = 2; unset(A::$l['k']); A::$m[3][0] .= 'x'; return A::$m[4] ??= 4;
    case 5: A::$i = 7; A::$f = 7; A::$s = 'seven'; A::$l = []; A::$o = new A; A::$o->x++; A::$u = A::$o; A::$k = 70; return A::$none = 1;
    case 6: A::$o ??= new B; A::$none ??= 3; return A::$none++;
    case 7: A::$u = &A::$i; A::$u++; A::$i++; A::$l[1] = &A::$k; A::$k++; $c = 'A'; $c::$f--; $n = 's'; A::$$n .= 'n'; return A::${'i'}++;
    default: unset(A::$l['k'], A::$m[3][0]); return [A::$i] = [8];
} }
$n = (int) ($_GET['n'] ?? $argv[1] ?? 0);
echo "request $n: ", A::all();
// (What was compiled and kept before is thrown away in some.)
if ($n % 7 == 6 && function_exists('opcache_reset')) opcache_reset();
foreach ([$n % 9, ($n + 4) % 9, $n % 9] as $op) try { echo ' ', $op, json_encode(op($op)), A::all(); } catch (Error $e) { echo ' ', $op, $e->getMessage(); }
echo ' ', B::$i, "\n";
