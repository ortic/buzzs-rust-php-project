<?php
$subjects = ['', 'abc', 'aXbXc', "é€aé", "line\nline\n", 'aab ab b', str_repeat('ab ', 50), "bad\xff", 'x=1;y=;z=3'];
$patterns = ['/a/', '/(a)(b)?/', '/x*/', '/x*/u', '/$/m', '/(?=(a))/', '/\b/', '/(\w)=(\d)?;?/', '/(?<n>a)(b)?/', '/a(*MARK:q)/', '/./u', '/nothing/', '/a\Kb/', '/(?=ab\K)/', '/(a)|(b)|(c)/'];
foreach ($patterns as $p) foreach ($subjects as $i => $s) {
    for ($k = 0; $k < 2; $k++) {
        $m = 'old';
        $r = preg_match_all($p, $s, $m);
        $line = "$p $i " . json_encode($r) . ' ' . preg_last_error_msg() . ' ' . md5(serialize($m));
        if (!$k) echo $line, strlen($s) < 12 ? ' ' . json_encode($m, JSON_PARTIAL_OUTPUT_ON_ERROR) : '', "\n"; elseif ($line !== $prev) echo "differs: $line\n";
        $prev = $line;
    }
}
preg_match_all('/(a)(b)?/', 'aab', $m); $copy = $m; $m[1][] = 'more'; $m[2][0] .= 'x'; $m['k'] = 1; unset($m[0]);
var_dump($copy, $m);
ini_set('pcre.jit', 0); ini_set('pcre.backtrack_limit', 50);
var_dump(preg_match_all('/(?:a+)+$/', str_repeat('a', 30) . 'b', $m), preg_last_error_msg(), $m);
ini_set('pcre.backtrack_limit', 1000000);
var_dump(preg_match_all('/(?:a+)+$/', 'aa', $m), preg_last_error_msg(), $m);
ini_set('pcre.jit', 1);
// Matches inside a callback, and after one that throws.
echo preg_replace_callback('/\w+/', function ($m) {
    preg_match_all('/(.)(.)?/', $m[0], $in);
    return count($in[0]) . preg_replace_callback('/./', fn($x) => ord($x[0]) . (preg_match('/(9)(8)?/', '98', $y) ? count($y) : ''), $m[0]);
}, 'ab cde f'), "\n";
try { preg_replace_callback('/a/', function () { preg_match('/(((((((((((((((((((((((((((((((((((a)))))))))))))))))))))))))))))))))))/', 'a', $m); echo count($m), "\n"; throw new Exception('out'); }, 'a'); } catch (Exception $e) { echo $e->getMessage(), "\n"; }
$f = new Fiber(function () { echo preg_replace_callback('/b/', fn($m) => Fiber::suspend($m[0]), 'abc'), "\n"; });
echo $f->start(), preg_match_all('/(a)/', 'aaa', $m), "\n"; $f->resume('B');
echo preg_replace_callback('/\d/', 'intval', 'a1'), preg_replace_callback('/a/', strtoupper(...) instanceof Closure ? fn($m) => 'A' : 0, 'a'), "\n";
class I { function __invoke($m) { return "[$m[0]]"; } }
echo preg_replace_callback('/a/', new I, 'cat'), preg_replace_callback('/a/', Closure::fromCallable([new I, '__invoke']), 'cat'), "\n";
echo preg_replace_callback('/a/', (function ($m) { return static::class . $this->x; })->bindTo(new class { public $x = 5; }, I::class), 'a'), "\n";
