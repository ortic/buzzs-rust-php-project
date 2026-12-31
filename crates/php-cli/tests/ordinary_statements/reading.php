<?php
// Reading a property of an object that is in a variable, in `$this` or in a
// temporary: what is read, and when the object of a temporary goes.
class Node
{
    public $next = null;
    public $v = 'v';
    public int $t = 1;
    public ?Node $typed = null;
    public int $un;
    public readonly array $ro;
    public $list = [1, 2];
    private $hidden = 'hidden';
    public $hook = 'raw' { get => $this->hook . " of $this->v"; }
    function __construct($v = 'v', $next = null) { $this->v = $v; $this->next = $next; $this->ro = [$v]; }
    function own() { return [$this->next->v, $this->next->hidden, $this->next->next->v ?? 'none', $this->ro[0], $this->next->ro[0]]; }
    function &ref() { return $this->next; }
    function next() { return $this->next; }
}
class Magic
{
    private $data = ['a' => 1];
    public $u = 'u';
    function __get($n) { echo "get $n "; return $n === 'self' ? $this : ($this->data[$n] ?? null); }
    function __isset($n) { echo "isset $n "; return true; }
}
class Last
{
    public $v = 'v';
    public $o;
    static $kept;
    function __construct(public $mode = '') { $this->o = new stdClass; $this->o->p = 'inner'; }
    function __destruct()
    {
        echo '~Last ';
        $this->v = 'changed';
        $this->o->p = 'changed';
        if ($this->mode === 'throw') { throw new Exception('from the destructor'); }
        if ($this->mode === 'keep') { self::$kept = $this; }
    }
}
class Child extends Node { public $more = 'more'; }
function make(...$a) { return new Node(...$a); }
function show(...$a) { echo json_encode($a), "\n"; }
function byref(&$x) { $x = 'written'; }
set_error_handler(function ($n, $m) { echo "<$m> "; return true; });

$n = new Node(1, new Node(2, new Node(3)));
for ($i = 0; $i < 3; $i++) {
    show($n->next->v, $n->next->next->v, make('f', $n)->next->v, make('g')->v, $n->next()->next->v, $n->ref()->v);
}
show(...$n->own());
// Classes one site sees.
foreach ([new Node('a', new Node('b')), new Node('c', new Child('d')), new Node('e', (object) ['v' => 'std']), new Node('f', new Magic), new Node('g', 5), new Node('h')] as $o) {
    show($o->next->v, $o->next->more ?? 'none', $o->next?->v);
}
// Typed, uninitialized, readonly, hooked, not accessible.
$o = new Node('x', new Node('y'));
$o->typed = $o->next;
show($o->typed->t, $o->typed->ro, $o->typed->list[1], $o->next->hook, $o->next->hook ?? 'none');
foreach (['un' => fn() => $o->next->un, 'un ??' => fn() => $o->next->un ?? 'unset', 'hidden' => fn() => $o->next->hidden, 'hidden ??' => fn() => $o->next->hidden ?? 'none', 'none' => fn() => $o->next->none] as $k => $f) {
    try { show($k, $f(), $f()); } catch (Error $e) { echo $k, ': ', $e->getMessage(), "\n"; }
}
unset($o->next->v);
show($o->next->v, $o->next->v ?? 'none');
// References in the property and in the way to it.
$x = 'x';
$o = new Node('r', new Node);
$o->next->v = &$x;
$y = $o->next->v;
$y = 'other';
$m = &$o->next;
show($o->next->v, $x, make('s', $m)->next->v);
$l = &$o->ref();
show($o->ref()->v, $l->v);
// Dynamic properties, numeric names, properties added and removed on the way.
$d = json_decode('{"a":{"b":{"c":[1,{"d":5}]}},"1":{"2":"two"}}');
for ($i = 0; $i < 3; $i++) {
    show($d->a->b->c[1]->d, $d->{'1'}->{'2'}, $d->a->none ?? 'none', isset($d->a->b->c), empty($d->a->b));
    $d->a->{"n$i"} = $i;
    if ($i == 1) { unset($d->a->b); $d->a->b = (object) ['z' => 1, 'c' => [0, (object) ['d' => 'again']]]; }
}
// __get.
$g = new Magic;
$h = (object) ['g' => $g];
show($h->g->a, $h->g->self->a, $h->g->u, $h->g->self->u, $h->g->zz ?? 'none', isset($h->g->a));
// Lazy objects.
$r = new ReflectionClass('Node');
$z = (object) ['ghost' => $r->newLazyGhost(function ($o) { echo 'init '; $o->__construct('ghost'); }), 'proxy' => $r->newLazyProxy(function ($o) { echo 'init '; return new Node('proxy'); })];
for ($i = 0; $i < 2; $i++) { show($z->ghost->v, $z->proxy->v); }
// The last handle: released once the value is read.
for ($i = 0; $i < 2; $i++) {
    show((new Last)->v);
    show((new Last)->o->p);
    $v = (new Last('keep'))->v; show($v, Last::$kept->v); Last::$kept = null;
    $a = [(new Last)->v, (new Last)->o]; show($a);
    try { $v = 'before'; $v = (new Last('throw'))->v; show('not reached'); } catch (Exception $e) { show($e->getMessage(), $v); }
    show((new Last)->v ?? 'none', (new Last)->nope ?? 'none');
}
$holder = new stdClass;
$holder->o = new Last;
$f = function () use ($holder) { $o = $holder->o; $holder->o = null; return $o; };
show($f()->v);
show((function () { $s = new stdClass; $s->a = new stdClass; $s->a->b = [1]; return $s; })()->a->b);
// As an argument: by value, by reference, of a function known late.
$o = new Node('arg', new Node('inner'));
$call = 'byref';
byref($o->next->v); show($o->next->v);
$call($o->next->list); show($o->next->list);
$call = 'show';
$call($o->next->v, $o->next()->v, $o->next->next);
// Not an object.
$o->next = null;
show($o->next->v, $o->next?->v, $o->next->v ?? 'none');
$o->next = 'text';
show($o->next->v, $o->next->v ?? 'none');
// While the object the property is read from is replaced.
$o = new Node('w', new Node('old'));
show([$o->next->v, $o->next = new Node('new'), $o->next->v][2]);
// `??` of a property that is not there, at one site for several classes.
class OnlyGet { function __get($n) { return "got $n"; } }
class OnlyIsset { function __isset($n) { echo "isset $n "; return false; } }
$stored = new ArrayObject(['x' => 'stored'], ArrayObject::ARRAY_AS_PROPS);
$lazy = $r->newLazyGhost(function ($o) { echo 'init '; $o->__construct('ghost'); });
foreach ([new stdClass, new Node, new OnlyGet, new OnlyIsset, $stored, $lazy, new Child, new DateInterval('P1D')] as $o) {
    $w = (object) ['o' => $o];
    for ($i = 0; $i < 3; $i++) {
        show($o->x ?? 'none', $w->o->x ?? 'none', isset($w->o->x->y), $w->o?->x ?? 'none');
        if ($i == 1 && $o instanceof stdClass) { $o->x = 'added'; }
    }
}
// `??` that asks `__isset()`, then `__get()`.
class Both { public $log = ''; private $d = ['x' => 'dx', 'n' => null]; function __isset($n) { $this->log .= "isset $n,"; return isset($this->d[$n]); } function __get($n) { $this->log .= "get $n,"; return $this->d[$n]; } }
class MakesNot { function __isset($n) { $this->$n = 'made'; return false; } }
class Again { public $deep = 0; function __isset($n) { $this->deep++; return ($this->x ?? null) === null && !isset($this->x); } function __get($n) { $this->deep++; return $this->x ?? 'inner'; } }
class Fails { function __isset($n) { throw new Exception("isset $n"); } }
class FailsLater { function __isset($n) { return 1; } function __get($n) { throw new Exception("get $n"); } }
class ByRef { private $v = [1]; function __isset($n) { return [0]; } function &__get($n) { return $this->v; } }
class Drops { static $kept; function __isset($n) { self::$kept = null; return true; } function __get($n) { return 'dropped'; } function __destruct() { echo '~Drops '; } }
class Hidden extends Both { private $x = 'private'; protected $n = 'protected'; function own() { return $this->x ?? 'none'; } }
class HiddenChild extends Hidden { }
class Unset_ { public $x = 1; public int $n = 1; function __construct() { unset($this->x, $this->n); } function __isset($n) { echo "isset $n "; return true; } function __get($n) { return 5; } }
class Stat { public static $x = 'static'; function __isset($n) { echo "isset $n "; return false; } }
foreach (['Both', 'MakesNot', 'Again', 'Fails', 'FailsLater', 'ByRef', 'Hidden', 'HiddenChild', 'Unset_', 'Stat'] as $c) {
    $o = new $c;
    $w = (object) ['o' => $o];
    for ($i = 0; $i < 3; $i++) {
        try { show($c, $o->x ?? 'none', $w->o->x ?? 'none', $o->n ?? 'none', (new $c)->x ?? 'none', $o?->x ?? 'none'); } catch (Exception $e) { show($e->getMessage()); }
        if ($i == 1) { try { @$o->x = 'set'; } catch (Error $e) { show($e->getMessage()); } }
    }
    show(get_object_vars($o), $o instanceof Hidden ? $o->own() : 0);
}
for ($i = 0; $i < 2; $i++) { Drops::$kept = new Drops; show(Drops::$kept->x ?? 'none'); show((new Drops)->x ?? 'none'); }
// isset() and empty() by name and of an object in a temporary.
class Seen
{
    public $a = 'a'; public $z = 0; public $nul = null; public $s0 = '0'; public $e = []; public $f = 0.0;
    protected $pro = 'pro'; private $pri = 'pri'; private $prinul = null; public readonly int $ro; public int $un; protected ?int $pun;
    public $hk { get => null; } public private(set) int $as = 1; public static $st = 1; public ?Seen $in = null;
    function __construct($in = null) { $this->in = $in; }
    function all($o) { $r = ''; foreach (NAMES as $n) { $r .= (int) isset($o->$n) . (int) empty($o->$n) . ' '; } return $r; }
    function gone() { unset($this->a, $this->pri); return $this; }
}
class SeenChild extends Seen { private $own = 1; public $more = 1; function child($o) { $r = ''; foreach (NAMES as $n) { $r .= (int) isset($o->$n) . (int) empty($o->$n) . ' '; } return $r; } }
class SeenAsks extends Seen { function __isset($n) { echo "[$n]"; return $n === 'pri' || $n === 'none'; } function __get($n) { return $n === 'pri' ? 0 : 1; } }
class SeenGoes extends Seen { function __destruct() { echo '~', $this->a, ' '; $this->a = null; } }
class SeenThrows extends Seen { function __destruct() { throw new Exception('gone'); } }
const NAMES = ['a', 'z', 'nul', 's0', 'e', 'f', 'pro', 'pri', 'prinul', 'ro', 'un', 'pun', 'hk', 'as', 'st', 'in', 'own', 'more', 'none', 'dy', 'x y', ''];
function outside($o) { $r = ''; foreach (NAMES as $n) { $r .= (int) isset($o->$n) . (int) empty($o->$n) . ' '; } return $r; }
foreach ([new Seen, new SeenChild, new SeenAsks, new Seen(new Seen), (new Seen)->gone(), (new SeenChild)->gone(), (new SeenAsks)->gone(), new ArrayObject(['a' => 1], 2), (object) ['a' => 1, 'dy' => 0]] as $o) {
    $o->dy = 'dynamic'; $x = null;
    if (!$o instanceof SeenAsks && !$o instanceof ArrayObject) { $o->none = &$x; }
    echo get_class($o), "\n", outside($o), "\n", (new Seen)->all($o), "\n", (new SeenChild)->child($o), "\n";
}
$o = new Seen(new Seen(new SeenChild));
$fn = fn($v) => $v;
for ($i = 0; $i < 3; $i++) {
    show(isset($o->in->a), isset($o->in->in->more), empty($o->in->z), isset($o->in->pri), empty($o->in->pri), isset($o->in->hk), isset($o->in->nul), isset($o->in->none), empty($o->in->dy), isset($o->in->in->in->a), empty($o->in->in->in->a));
    show(isset($fn(5)->a), isset($fn(null)->a), empty($fn('text')->a), isset($fn(new SeenAsks)->none), empty($fn(new SeenAsks)->pri));
    show(isset((new SeenGoes)->a), empty((new SeenGoes)->z), isset((new SeenGoes)->none));
    if (isset((new SeenGoes)->a)) { echo "yes\n"; }
    if (!empty((new SeenGoes)->z)) { echo "no\n"; }
    try { $r = 'before'; $r = isset((new SeenThrows)->a); } catch (Exception $e) { show($e->getMessage(), $r); }
    if ($i == 1) { unset($o->in->a); $o->in->in->more = null; }
}
// A static property of the name hides a dynamic one from outside; what `__isset()` is asked, and with what guard.
class Hides { private static $ps = 1; protected static $qs = 1; function mk() { @$this->ps = 'dyn'; @$this->qs = 'dyn'; $this->dy = 'dyn'; return $this; } }
class HidesChild extends Hides { function __isset($n) { echo "[isset $n]"; return true; } }
class Guard
{
    private $p = 'p'; private $u; protected ?int $t; public int $w; public $log = '';
    function __construct() { unset($this->u); }
    function __isset($n) { $this->log .= "isset $n,"; $r = ''; foreach (['p', 'u', 't', 'w', $n] as $m) { $r .= (int) isset($this->$m); } $this->log .= "$r,"; return asked($this, $n); }
    function __get($n) { $this->log .= "get $n,"; return asked($this, $n) ? 1 : 0; }
}
class LetsGo { private $p = 1; function __isset($n) { global $gone, $name; $gone = null; $name = 'other'; echo "[isset $n]"; return true; } function __get($n) { echo "[get $n]"; return $n; } function __destruct() { echo '~'; } }
class AskThrows { private $p = 1; function __isset($n) { throw new Exception("isset $n"); } }
function asked($o, $n) { $r = isset($o->$n); $o->log .= 'in ' . (int) $r . ','; return !$r; }
for ($i = 0; $i < 2; $i++) {
    foreach ([(new Hides)->mk(), @(new HidesChild)->mk()] as $o) {
        foreach (['ps', 'qs', 'dy'] as $n) { show($n, isset($o->$n), $o instanceof HidesChild ?: empty($o->$n)); }
        show(isset($o->ps), empty($o->ps), isset($o->qs), isset($o->dy), empty($o->dy));
        foreach (['ps', 'qs', 'dy'] as $n) { try { $o->$n .= 'c'; } catch (Error $e) { echo $e->getMessage(), ' '; } }
        try { $o->ps .= 'c'; } catch (Error $e) { echo $e->getMessage(), ' '; } $o->dy .= 'c';
        echo json_encode((array) $o), "\n";
    }
    $o = new Guard;
    foreach (['p', 'u', 't', 'w', 'none', 'p', 'none'] as $n) { $o->log = ''; show($n, isset($o->$n), empty($o->$n), $o->log); }
    foreach (['p', 'none'] as $n) { $gone = new LetsGo; $name = $n; show(isset($gone->$name), $name); $gone = new LetsGo; $name = $n; show(empty($gone->$name), $name); }
    $o = new AskThrows; $r = 'before';
    foreach (['p', 'none'] as $n) { try { $r = isset($o->$n); } catch (Exception $e) { show($e->getMessage(), $r); } }
}
