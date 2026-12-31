<?php
// The value assigned is an undefined variable. When the handler of its warning
// throws, the assignment goes on with null, the exception pending: no other PHP
// code runs in it, and an error of its own has the exception as its previous.
#[AllowDynamicProperties]
class A
{
    public $d = 'd';
    public int $t = 1;
    public ?int $n = 1;
    public static $s = 's';
    public static int $i = 1;
    private $p = 'p';
    public private(set) int $w = 1;
    function self() { $this->d = $no; }
    function added() { $this->q = $no; }
    function arr() { $this->d['k'] = $no; }
}
class Plain { public string $s = 's'; public false $f = false; }
class Magic
{
    public $u = 'u';
    function __get($n) { return 'got'; }
    function __set($n, $v) { echo "set $n "; var_dump($v); }
}
class Guarded { function __set($n, $v) { $this->$n = $no; } }
class Hooked
{
    public $h = 'h' { set { echo 'hook '; var_dump($value); $this->h = $value; } }
    public $r { get => 'virtual'; }
}
class Once { function __construct(public readonly mixed $r = 1) {} function f() { $this->r = $no; } }
class D { function __construct(public $throws = false) {} function __destruct() { echo '~D '; if ($this->throws) { throw new LogicException('D'); } } }
class S { function __toString(): string { echo 'toString '; return 'p'; } }

function show($o) { return json_encode(is_object($o) ? (array) $o : $o); }
function show_all(&$o) { return show($o); }

$cases = [
    'new' => function () { $o = new stdClass; try { $o->p = $no; } finally { echo show($o); } },
    'old' => function () { $o = new stdClass; $o->p = 1; try { $o->p = $no; } finally { echo show($o); } },
    'reference' => function () { $o = new stdClass; $x = 5; $o->p = &$x; try { $o->p = $no; } finally { echo show($o), show($x); } },
    'result' => function () { $o = new stdClass; $r = 'r'; try { $r = $o->p = $no; } finally { echo show($o), $r; } },
    'declared' => function () { $o = new A; try { $o->d = $no; } finally { echo show($o->d); } },
    'typed' => function () { $o = new A; try { $o->t = $no; } finally { echo show($o->t); } },
    'nullable' => function () { $o = new A; try { $o->n = $no; } finally { echo show($o->n); } },
    'typed, referenced' => function () { $o = new A; $x = &$o->t; try { $o->t = $no; } finally { echo show($x); } },
    'its reference' => function () { $o = new A; $x = &$o->t; try { $x = $no; } finally { echo show($x); } },
    'nullable, referenced' => function () { $o = new A; $x = &$o->n; try { $x = $no; } finally { echo show($o->n); } },
    'private' => function () { $o = new A; try { $o->p = $no; } finally { echo show($o->d); } },
    'private(set)' => function () { $o = new A; try { $o->w = $no; } finally { echo show($o->w); } },
    '$this' => function () { $o = new A; try { $o->self(); } finally { echo show($o->d); } },
    '$this, added' => function () { $o = new A; try { $o->added(); } finally { echo show($o->q ?? 'none'), count((array) $o); } },
    '$this, array' => function () { $o = new A; try { $o->arr(); } finally { echo show($o->d); } },
    'by name' => function () { $o = new stdClass; $n = 'p'; try { $o->$n = $no; } finally { echo show($o); } },
    'by name, old' => function () { $o = new stdClass; $n = 'p'; $o->p = 1; try { $o->$n = $no; } finally { echo show($o); } },
    'by number' => function () { $o = new stdClass; $n = 7; try { $o->$n = $no; } finally { echo show($o); } },
    'by object' => function () { $o = new stdClass; $n = new S; try { $o->$n = $no; } finally { echo show($o); } },
    'undefined name' => function () { $o = new stdClass; try { $o->$no = 1; } finally { echo show($o); } },
    'undefined name, magic' => function () { $o = new Magic; try { $o->$no = 1; } finally { echo show($o); } },
    'both undefined' => function () { $o = new stdClass; try { $o->$no = $nor; } finally { echo show($o); } },
    'not allowed' => function () { $o = new Plain; try { $o->p = $no; } finally { echo show($o); } },
    '__set' => function () { $o = new Magic; try { $o->p = $no; } finally { echo show($o); } },
    '__set, declared' => function () { $o = new Magic; try { $o->u = $no; } finally { echo show($o); } },
    '__set, unset' => function () { $o = new Magic; unset($o->u); try { $o->u = $no; } finally { echo show($o); } },
    'in __set' => function () { $o = new Guarded; try { $o->p = 1; } finally { echo show($o); } },
    'hook' => function () { $o = new Hooked; try { $o->h = $no; } finally { echo show($o->h); } },
    'no set hook' => function () { $o = new Hooked; try { $o->r = $no; } finally { echo show($o->r); } },
    'readonly' => function () { $o = new Once; try { $o->f(); } finally { echo show($o->r); } },
    'static' => function () { try { A::$s = $no; } finally { echo show(A::$s); A::$s = 's'; } },
    'static typed' => function () { try { A::$i = $no; } finally { echo show(A::$i); } },
    'static, result' => function () { $r = 'r'; try { $r = A::$s = $no; } finally { echo show(A::$s), $r; A::$s = 's'; } },
    'static, by name' => function () { $c = 'A'; $n = 's'; try { $c::$$n = $no; } finally { echo show(A::$s); A::$s = 's'; } },
    'static, none' => function () { try { A::$none = $no; } finally { echo show(A::$s); } },
    'array' => function () { $a = []; try { $a['k'] = $no; } finally { echo show($a); } },
    'array, old' => function () { $a = ['k' => 1]; try { $a['k'] = $no; } finally { echo show($a); } },
    'array, appended' => function () { $a = []; try { $a[] = $no; } finally { echo show($a); } },
    'variable' => function () { $a = 1; try { $a = $no; } finally { echo show($a); } },
    'variable, result' => function () { $a = 1; $b = 2; try { $b = $a = $no; } finally { echo show([$a, $b]); } },
    'variable, referenced' => function () { $a = 1; $b = &$a; try { $a = $no; } finally { echo show($b); } },
    'variable by name' => function () { $a = 1; $n = 'a'; try { $$n = $no; } finally { echo show($a); } },
    'two levels' => function () { $o = new stdClass; $o->a = new stdClass; try { $o->a->b = $no; } finally { echo show($o->a); } },
    'in a list' => function () { $l = [new stdClass]; try { $l[0]->b = $no; } finally { echo show($l[0]); } },
    'of a call' => function () { $o = new stdClass; $f = fn() => $o; try { $f()->b = $no; } finally { echo show($o); } },
    'array in a property' => function () { $o = new stdClass; $o->a = [1]; try { $o->a['x'] = $no; } finally { echo show($o); } },
    'of an int' => function () { $o = 5; try { $o->p = $no; } finally { echo show($o); } },
    'of null' => function () { $o = null; try { $o->p = $no; } finally { echo show($o); } },
    'of nothing' => function () { try { $o->p = $no; } finally { echo show($o ?? 'none'); } },
    'of a closure' => function () { $o = function () {}; try { $o->p = $no; } finally { echo 'closure'; } },
    'of an ArrayObject' => function () { $o = new ArrayObject([1], ArrayObject::ARRAY_AS_PROPS); try { $o->p = $no; } finally { echo show($o->getArrayCopy()); } },
    'of a DateInterval' => function () { $o = new DateInterval('P3D'); try { $o->d = $no; } finally { echo show($o->d); } },
    'op=' => function () { $o = new stdClass; $o->p = 1; try { $o->p += $no; } finally { echo show($o); } },
    'op=, refused' => function () { $o = new Plain; try { $o->f .= $no; } finally { echo show($o); } },
    '??=' => function () { $o = new stdClass; try { $o->p ??= $no; } finally { echo show($o); } },
    'literal' => function () { $a = 1; try { $a = [1, $no]; } finally { echo show($a); } },
    'lazy' => function () { $o = (new ReflectionClass('A'))->newLazyGhost(function ($o) { echo 'init '; }); try { $o->d = $no; } finally { echo show($o->d); } },
    'lazy, made' => function () { $o = (new ReflectionClass('A'))->newLazyProxy(function ($o) { echo 'init '; return new A; }); echo $o->d; try { $o->d = $no; } finally { echo show($o->d); } },
    'destructor' => function () { $o = new stdClass; $o->p = new D; try { $o->p = $no; } finally { echo show($o); } },
    'destructor that throws' => function () { $o = new stdClass; $o->p = new D(true); try { $o->p = $no; } finally { echo show($o); } },
    'destructor, declared' => function () { $o = new A; $o->d = new D(true); try { $o->d = $no; } finally { echo show($o->d); } },
    'destructor, static' => function () { A::$s = new D(true); try { A::$s = $no; } finally { echo show(A::$s); A::$s = 's'; } },
    'destructor, variable' => function () { $a = new D(true); try { $a = $no; } finally { echo show($a); } },
    'destructor, reference' => function () { $a = new D; $b = &$a; try { $a = $no; } finally { echo show($b); } },
];
foreach ([false, true] as $throws) {
    set_error_handler(function ($n, $m) use ($throws) {
        echo "<$m>";
        if ($throws) {
            throw new Exception('E');
        }
        return true;
    });
    foreach ($cases as $k => $f) {
        echo $throws ? 'throws' : 'goes on', ", $k: ";
        try {
            $f();
        } catch (Throwable $e) {
            for ($sep = ' '; $e; $e = $e->getPrevious(), $sep = ' <- ') {
                echo $sep, get_class($e), ' ', $e->getMessage();
            }
        }
        echo "\n";
    }
}
// Only warnings go to the handler: what else is reported is shown.
set_error_handler(function ($n, $m) { throw new Exception($m); }, E_WARNING);
ob_start(fn($s) => preg_replace('~ in /.* on line~', ' on line', $s));
try {
    $o = new Plain;
    $o->p = $no;
} catch (Exception $e) {
    echo $e->getMessage(), ' ', show($o), "\n";
}
