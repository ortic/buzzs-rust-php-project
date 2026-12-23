<?php
// `static::$x` and `$class::$x` at one site, from several classes.
abstract class Model
{
    protected static array $booted = [];
    public static $table = 'models';
    private static int $hidden = 1;
    protected static ?string $name = null;
    public static int $n = 0;
    public static int $typed;
    public static function table() { return static::$table; }
    public static function setTable($t) { static::$table = $t; return isset(static::$table) ? static::$table : 'none'; }
    public static function boot() { static::$booted[static::class] = count(static::$booted); return static::$booted; }
    public static function hidden() { return static::$hidden; }
    public static function name() { return static::$name ??= strtolower(static::class); }
    public static function inc() { static::$n++; ++static::$n; return static::$n--; }
    public static function hasName() { return [isset(static::$name), empty(static::$n)]; }
    public function obj() { return static::$table . $this::$table; }
    public static function typed() { try { return static::$typed; } catch (Error $e) { return $e->getMessage(); } }
    public static function &ref() { return static::$table; }
}
class User extends Model { public static $table = 'users'; protected static ?string $name = null; public static int $n = 10; }
class Post extends Model { public static $table = null; private static int $hidden = 2; }
class Draft extends Post { public static $table = ['d']; public static int $typed = 5; }
trait T { public static $t = 1; public static function t() { return ++static::$t; } }
class A { use T; } class B { use T; } class C extends A {}
function read($c) { return $c::$table; }
function bump($c) { return $c::$n += 2; }

for ($i = 0; $i < 3; $i++) {
    foreach ([User::class, Post::class, Draft::class, User::class] as $c) {
        echo $c, ' ', json_encode([$c::table(), read($c), bump($c), $c::name(), $c::inc(), $c::hasName(), (new $c)->obj(...)::class, $c::typed()]), "\n";
        try { echo $c::hidden(), "\n"; } catch (Error $e) { echo $e->getMessage(), "\n"; }
    }
    $r = &User::ref(); $r = "users$i"; unset($r);
    Post::setTable("posts$i"); Draft::$typed = $i;
    echo json_encode([(new User)->obj(), (new Post)->obj(), Draft::boot(), User::boot(), A::t(), B::t(), C::t()]), "\n";
}
$f = function () { return [static::$table, self::$table]; };
foreach ([User::class, Post::class, User::class] as $c) { echo json_encode(Closure::bind($f, null, $c)()), json_encode(Closure::bind($f, new $c, Model::class)()), "\n"; }
foreach (['User', 'Nope', 'Post'] as $c) { try { var_dump(isset($c::$table), read($c)); } catch (Error $e) { echo $e->getMessage(), "\n"; } }
function missing($c) { return $c::$zip; }
foreach (['User', 'Post'] as $c) { try { missing($c); } catch (Error $e) { echo $e->getMessage(), "\n"; } }

// Getters of reflection objects, asked again and again at one site.
#[Attribute] class Tag { public function __construct(public string $v = '') {} }
#[Tag('c')] class Tagged { #[Tag('m')] public static function m(#[Tag('p')] int $a, string ...$rest) {} public function n($x = 1) {} }
function plain($q) {} #[Tag('f')] function marked() {}
$subjects = [
    new ReflectionMethod('Tagged', 'm'), new ReflectionMethod('Tagged', 'n'), new ReflectionFunction('plain'), new ReflectionFunction('marked'),
    new ReflectionFunction('strlen'), new ReflectionFunction(fn ($z) => 1), new ReflectionMethod('ArrayObject', 'count'), new ReflectionClass('Tagged'),
    new ReflectionClass('User'), new ReflectionClass('ArrayObject'), new ReflectionClass('Attribute'), new ReflectionParameter(['Tagged', 'm'], 0),
    new ReflectionParameter(['Tagged', 'm'], 1), new ReflectionParameter('strlen', 0), new ReflectionParameter('max', 1), new ReflectionMethod(fn () => 1, '__invoke'),
];
foreach ($subjects as $s) {
    $a = $s->getAttributes();
    echo get_class($s), ' ', $s->getName(), ' ', count($a), ' ', $a ? json_encode($a[0]->getArguments()) : '-', ' ', count($s->getAttributes(Tag::class)), "\n";
    if ($s instanceof ReflectionParameter) { var_dump($s->isVariadic()); } elseif ($s instanceof ReflectionFunctionAbstract) { var_dump($s->isStatic()); }
}
try { $subjects[0]->getAttributes('Tag', 9); } catch (Error $e) { echo $e->getMessage(), "\n"; }
$empty = $subjects[1]->getAttributes(); $empty[] = 1; var_dump(count($subjects[1]->getAttributes()));

// Generators that delegate, read in turns with other objects.
function leaf($n) { for ($i = 0; $i < $n; $i++) { $got = yield $i => $n; if ($got) { echo "got $got\n"; } } return "r$n"; }
function tree($d) { if ($d) { $r = yield from tree($d - 1); yield $r; yield from [1, 2]; } return yield from leaf($d + 1); }
$g = tree(3); $h = tree(2); $n = 0;
while ($g->valid() || $h->valid()) { echo $g->key(), '=', $g->current(), ' ', $h->key(), '=', $h->current(), '; '; $n++ % 3 ? $g->next() : $g->send("s$n"); $h->next(); }
echo $g->getReturn(), $h->getReturn(), "\n";
