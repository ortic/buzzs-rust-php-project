<?php
// Chains of concatenations: `$a . 'x' . $b . ...`, each step onto the result
// of the one before.
class T
{
    public function __construct(public string $s, public ?Closure $f = null) {}
    public function __toString(): string
    {
        echo "<$this->s>";
        if ($this->f) {
            ($this->f)();
        }
        return $this->s;
    }
    public function __destruct()
    {
        echo "~$this->s ";
    }
}

function id($v)
{
    return $v;
}

echo "-- order of conversions\n";
$b = 'before';
$o = new T('o', function () use (&$b) { $b = 'changed'; });
var_dump('a' . $b . $o . $b . '.');
$b = 'before';
var_dump($b . '-' . $b . $o . $b);
$b = 'before';
var_dump($o . $b . $o . '.' . new T('new') . $b);
$n = 5;
$p = new T('p', function () use (&$n) { $n = 1.5; });
var_dump($n . '/' . $n . $p . $n . '/' . $n);

echo "-- a conversion that throws\n";
function thrower($x)
{
    $t = new T('t', function () { throw new Exception('no string'); });
    try {
        return $x . '1' . $x . '2' .
            $t .
            new T('never') . $x;
    } catch (Exception $e) {
        return get_class($e) . '@' . $e->getLine() . ':' . $e->getMessage();
    }
}
var_dump(thrower('x'));
var_dump(thrower(new T('arg')));

echo "-- undefined variables\n";
set_error_handler(function ($no, $msg, $file, $line) use (&$y) {
    echo "[$msg @$line]";
    $y = 'set';
    return true;
});
$x = 'x';
var_dump($x . '1' . $x . $undef . $x . '2' . $x);
$y = 'y';
var_dump($x . '1' . $y .
    $undef .
    $y . '2' . $x);
var_dump($undef . '1' . $y . $undef);
$y = 'y';
var_dump($x . '-' . $y . [] . $y . '-' . $x);
restore_error_handler();

echo "-- a handler that throws\n";
set_error_handler(function ($no, $msg) {
    throw new ErrorException($msg);
});
function in_the_middle($a)
{
    try {
        return $a . 'one' . $a . $missing . $a . 'two';
    } catch (ErrorException $e) {
        return $e->getMessage() . '@' . $e->getLine();
    }
}
var_dump(in_the_middle(str_repeat('m', 20)));
var_dump(in_the_middle(new T('tmp')));
restore_error_handler();

echo "-- references, null, bool, numbers\n";
$v = 'v';
$r = &$v;
$i = 7;
$j = &$i;
$z = null;
$k = &$z;
var_dump($r . '-' . $v . '-' . $r);
var_dump($j . '-' . $i . '-' . $j . $k . $z . '.');
var_dump($r . true . $r . false . $r . 1.0 . $r . 0.1 . $r . -0.0 . 1e100);
var_dump(PHP_INT_MIN . $v . PHP_INT_MAX . $v . -1 . $v . 0);
$min = PHP_INT_MIN;
$max = PHP_INT_MAX;
$neg = -10;
var_dump($min . ',' . $max . ',' . $neg . ',' . $i);

echo "-- the variable itself\n";
$a = 'a';
$c = $a;
$a = $a . 'x' . $a . 'y' . $a;
var_dump($a, $c);
$a .= $a . 'z' . $c . $a;
var_dump($a);
$a = str_repeat('l', 30);
$a = $a . '1' . $a;
$c = $a;
$a = $a . '2' . $c . '3';
$c .= '!';
var_dump($a, $c);

echo "-- empty and short results\n";
$e = '';
$one = 'q';
foreach (['', 'q', null, 0] as $w) {
    var_dump($e . $w . $e, $w . $e . $one, $e . $e . $w . $e, $one . $e . $w . $one);
}
$s = id('') . $e . 'k' . $e;
$arr = [$s => 1, 'k' => 2];
var_dump(count($arr), $s === 'k', $s . '' . $e === 'k');
$copy = $one . $e . $e;
$copy[0] = 'Q';
var_dump($one, $copy);

echo "-- temporaries on the left\n";
var_dump(id('left') . '1' . $one . '2');
var_dump(id(str_repeat('s', 25)) . '1' . $one . '2' . $e);
var_dump(id($e) . id(str_repeat('s', 25)) . '1' . $one);
var_dump(id(12) . '1' . $one . id(null) . $one . '.' . $one);
$shared = str_repeat('h', 25);
$res = id($shared) . '+' . $one . '+' . $one;
var_dump($shared, $res);
var_dump(($one . $one) . ($one . '1' . $one) . '2' . $one);
var_dump(new T('obj') . '1' . $one . $one);

echo "-- long chains\n";
$l = 'L';
var_dump($l . 1 . $l . 2 . $l . 3 . $l . 4 . $l . 5 . $l . 6 . $l . 7 . $l . 8 . $l . 9 . $l . $e . $l);
var_dump($l . $i . $l . $i . $l . $i . $l . $i . $l . $i . $l . $i . $l . $i . $l . $i . $l . $z . $i);
foreach ([1, 100, 1500, 1519, 1520, 1521, 3000, 5000, 70000] as $n) {
    $big = str_repeat('b', $n);
    $res = $big . '-' . $big . '=' . $big;
    var_dump(strlen($res), md5($res));
    $res .= '[' . $res . ']' . $n . $res;
    var_dump(strlen($res), md5($res));
}

echo "-- as keys, arguments, operands\n";
$m = ['a-b-1' => 'found'];
[$p1, $p2] = ['a', 'b'];
var_dump($m[$p1 . '-' . $p2 . '-' . 1] ?? 'none', isset($m[$p1 . '-' . $p2 . '-']));
var_dump(strtoupper($p1 . '-' . $p2 . '-'), $p1 . '-' . $p2 === 'a' . '-' . $p2);
if ($p1 . $z . $z) {
    echo "true\n";
}
$num = '1' . $z . '2' . $z;
var_dump($num + 1, [$num => 1]);

echo "-- generators and finally\n";
function g($a)
{
    try {
        $x = $a . '1' . (yield $a . '-' . $a . '-') . '2' . $a . '3';
        yield $x . $a . $x;
    } finally {
        echo $a . 'fin' . $a . "\n";
    }
}
$g = g('g');
var_dump($g->current(), $g->send('sent'));
unset($g);

echo "-- conversions in a hash and utf-8\n";
$u = 'é';
$t = $u . 'x' . $u . 'ü';
var_dump(preg_match('/^.{4}$/u', $t), json_encode($u . "\xff" . $u . 'a'), json_encode($t . '1' . $u));
var_dump(hash('crc32b', $t . $t . $t), $t . $t . $t == $t . ($t . $t));
$h = $t . '1' . $t;
$ha = [$h => 1];
$h .= $u . '2' . $u;
var_dump(isset($ha[$h]), $h);
