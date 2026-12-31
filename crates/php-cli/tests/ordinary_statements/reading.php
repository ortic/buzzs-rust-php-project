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
