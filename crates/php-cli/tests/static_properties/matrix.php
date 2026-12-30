<?php
// matrix.php FROM STEP: every STEP-th combination of a type, an operation, a
// way to name the property and what else holds its value. Each site runs
// three times: at the second and third the property is known there.
[, $from, $step] = $argv;
set_error_handler(function ($no, $msg) { echo "[$msg] "; return true; });
class V { public $x = 1; public array $l = [1]; function __construct(public string $n = 'v') { } function __destruct() { echo "~$this->n "; } function __toString(): string { return "S$this->n"; } }
class W extends V { } class H { public int|string|null $z; }
function byref(&$r) { $r = is_int($r) ? $r + 7 : $r; } function byval($v) { return s($v); } function set(&$r, $v) { $r = $v; }
function s($v) { if ($v instanceof V) return $v::class . $v->n . json_encode($v->x) . json_encode($v->l); if (is_object($v)) return $v::class; if (is_array($v)) { $o = []; foreach ($v as $k => $x) $o[] = "$k:" . s($x); return '[' . implode(',', $o) . ']'; } return is_float($v) ? 'f' . $v : (is_string($v) ? "'$v'" : json_encode($v)); }
$types = ['' => ['null', '5', "'ab'", '[1, 2]'], 'int' => ['5', PHP_INT_MAX], '?int' => ['null', '5'], 'float' => ['1.5'], 'string' => ["'ab'", "'9'"], '?string' => ['null', "'x'"], 'bool' => ['false', 'true'], 'array' => ['[1, 2]', "['k' => ['n' => 1], 's' => 'q', 3 => 3]"], '?array' => ['null', '[1]'],
    'mixed' => ['null', '7', '[3]'], 'int|string' => ['1', "'z'"], '?V' => ['null', 'new V'], 'V|array' => ['new V', '[1]'], 'iterable' => ['[1]'], 'false|int' => ['false', '3'], 'self' => ['undef'], 'int ' => ['undef'], '?array ' => ['undef']];
$ops = ['@++' => '@++', '--@' => '$r = --@', '@--' => '$r = @--', '+= 1' => '@ += 1', '+= 1.5' => '$r = @ += 1.5', '-= $i' => '@ -= $i', '*= 3' => '$r = @ *= 3', '.= "x"' => '@ .= "x"', '.= $i' => '$r = @ .= $i', '|= 4' => '@ |= 4', '/= 2' => '@ /= 2', '%= 4' => '$r = @ %= 4', '<<= 1' => '@ <<= 1', '**= 2' => '@ **= 2', '+= [..]' => '@ += [5 => 5]', '+= "2"' => '@ += "2"', '.= object' => '@ .= new V("t")', '??=' => '$r = @ ??= 6', '+= undefined' => '@ += $undefined',
    '= int' => '@ = $i', '= "7"' => '$r = @ = "7"', '= string' => '@ = "s$i"', '= null' => '@ = null', '= array' => '@ = [$i]', '= float' => '@ = 2.0', '= object' => '@ = new V("o$i")', '= child' => '$r = @ = new W("w$i")', '= true' => '@ = true', '= itself' => '@ = @', '= undefined' => '@ = $undefined', '= &' => '$q = 4; @ = &$q; $q = 5', '= & string' => '$q = "q"; @ = &$q; $q .= 5',
    '& =' => '$r = &@; $r = $i', '& "x"' => '$r = &@; $r = "x"', 'byref' => 'byref(@)', 'set' => 'set(@, $i)', 'set "y"' => 'set(@, "y")', 'byval' => '$r = byval(@)', 'read' => '$r = @', 'isset' => '$r = isset(@)', 'empty' => '$r = empty(@)', '??' => '$r = @ ?? "none"', 'unset' => 'unset(@)',
    '[] =' => '@[] = $i', '["k"] =' => '$r = @["k"] = $i', '[1] .=' => '@[1] .= "z"', '[0]++' => '@[0]++', '["k"]["n"] =' => '@["k"]["n"] = $i', '["k"][] =' => '@["k"][] = $i', '["s"] ??=' => '@["s"] ??= 8', 'unset [0]' => 'unset(@[0])', 'unset ["k"]["n"]' => 'unset(@["k"]["n"])', '& [0]' => '$r = &@[0]; $r = $i', 'byref [0]' => 'byref(@[0])', 'isset [0]' => '$r = isset(@[0])', '[0] read' => '$r = @[0]', '["n"]["m"] ??' => '$r = @["n"]["m"] ?? 1', 'list' => '[@, $r] = [$i, 1]', 'foreach as' => 'foreach ([$i, $i + 1] as @);', 'foreach &' => 'foreach (@ as &$v) { $v = $i; }', 'foreach' => '$r = 0; foreach (@ as $v) { $r .= s($v); }',
    '->x =' => '@->x = $i', '->x++' => '@->x++', '->l[] =' => '@->l[] = $i', '->x .=' => '$r = @->x .= "y"', 'unset ->x' => 'unset(@->x)', 'closure' => '$f = function () { return @++; }; $r = $f()', 'global &' => 'global $gl; $gl = 3; @ = &$gl; $gl++'];
$ways = ['A::$p' => 'A::$p', 'self' => 'self::$p', 'static' => 'static::$p', 'parent' => 'parent::$p', 'child' => 'B::$p', '$c' => '$c::$p', '$$n' => 'A::$$n', '$o' => '$o::$p'];
$holds = ['', 'ref', 'ref once', 'typed ref', 'other class'];
$n = 0; $k = -1;
foreach ($types as $type => $inits) foreach ($inits as $init) foreach ($ops as $on => $op) foreach ($ways as $wn => $way) foreach ($holds as $h) {
    // (All ways of the plain state, all states of the plain way.)
    if ($h !== '' && $wn !== 'A::$p' && $wn !== 'static') continue;
    if (++$k % $step != $from) continue;
    $a = 'A' . ++$n; $t = $type === 'self' ? $a : trim($type); $d = $init === 'undef' ? '' : (str_contains($init, 'new') ? '' : " = $init");
    $body = 'for ($i = 1; $i < 4; $i++) { $r = "-"; try { ' . str_replace(['@', 'A::'], [$way, "$a::"], $op) . '; echo is_string($r) && $r === "-" ? "" : "=", $r === "-" ? "" : s($r), " "; } catch (Error $e) { echo $e::class, " ", $e->getMessage(), " "; $e = null; } unset($r, $f, $v); echo ' . "$a::show(), '; '; }";
    eval("class $a { public static $t \$p$d; private static ?int \$q = 1; static function show() { try { return s(self::\$p); } catch (Error \$e) { return '(' . \$e->getMessage() . ')'; } } static function run(\$c, \$n, \$o) { " . str_replace('parent::', 'self::', $body) . " } } class B$a extends $a { static function run(\$c, \$n, \$o) { " . str_replace('B::', "B$a::", $body) . ' } }');
    $c = $wn === 'parent' || $wn === 'child' || $n % 3 == 0 ? "B$a" : $a;
    if (str_contains($init, 'new')) $a::$p = new V('i');
    $keep = null; $holder = null;
    if ($wn === 'child') { $c = "B$a"; }
    echo "$k $type $init, $on, $wn, $h: ";
    try { switch ($h) { case 'ref': $keep = &$a::$p; break; case 'ref once': $keep = &$a::$p; unset($keep); $keep = null; break; case 'typed ref': $holder = new H; $holder->z = &$a::$p; break; case 'other class': eval("class C$n { public static int|array|null \$z; }"); $z = "C$n"; $z::$z = &$a::$p; break; } } catch (Error $e) { echo '!', $e->getMessage(), ' '; $e = null; }
    $c::run($a, 'p', new $c);
    // (What the property holds goes now, not at the end.)
    unset($keep); $holder = null; echo '| ';
    foreach ([null, 0, '', [], false] as $v) { try { $a::$p = $v; break; } catch (Error $e) { $e = null; } }
    echo "\n";
}
echo $k + 1, " combinations\n";
