<?php
// The first and later calls of built-in methods, static ones and `parent::`.
function t(string $name, callable $f): void {
    echo "-- $name\n";
    try { var_dump($f()); }
    catch (Throwable $e) {
        echo get_class($e), ': ', $e->getMessage(), ' @', $e->getLine(), "\n", $e->getTraceAsString(), "\n";
    }
}
class MyDate extends DateTimeImmutable {
    static function make($s) { return self::createFromFormat('Y-m-d H:i', $s); }
    static function up($s) { return parent::createFromFormat('Y-m-d H:i', $s); }
    static function late($s) { return static::createFromFormat('Y-m-d H:i', $s); }
    function format(string $f): string { return '<' . parent::format($f) . '>'; }
    function viaSelf() { return DateTimeImmutable::format('Y'); }
}
class Sub extends MyDate {}
class Arr extends ArrayObject {
    public $log = [];
    function offsetGet($k): mixed { $this->log[] = $k; return parent::offsetGet($k); }
    function count(): int { return parent::count() + 100; }
    function bad() { return parent::offsetSet(); }
    function dead() { return parent::nothing(); }
    function __destruct() { echo "~Arr\n"; }
}
class Str { function __toString(): string { return 'Y-m-d'; } }
class Thrower { function __toString(): string { throw new RuntimeException('no string'); } }
class Fib { static function go() { return Fiber::suspend(5); } }
class Scoped {
    private $secret = 42;
    function bound() { return Closure::bind(function () { return $this->secret; }, $this); }
    function from() { return Closure::fromCallable([$this, 'hidden']); }
    private function hidden() { return 'hidden ' . $this->secret; }
}
function boom() { throw new LogicException('argument'); }
for ($i = 0; $i < 2; $i++) {
    t('static', fn() => DateTime::createFromFormat('Y-m-d H:i', '2024-02-03 04:05')->format('c'));
    t('static class', fn() => get_class(MyDate::createFromFormat('Y-m-d H:i', '2024-02-03 04:05')));
    t('self', fn() => get_class(Sub::make('2024-02-03 04:05')));
    t('parent', fn() => get_class(Sub::up('2024-02-03 04:05')));
    t('late', fn() => get_class(Sub::late('2024-02-03 04:05')));
    t('parent method', fn() => Sub::make('2024-02-03 04:05')->format('Y'));
    t('named ancestor', fn() => Sub::make('2024-02-03 04:05')->viaSelf());
    t('fails', fn() => DateTime::createFromFormat('Y-m-d', 'nonsense'));
    t('errors', fn() => DateTime::getLastErrors()['error_count']);
    t('coerced', fn() => DateTime::createFromFormat(new Str, '2020-02-02') instanceof DateTime);
    t('coercion throws', fn() => DateTime::createFromFormat(new Thrower, '2020-02-02'));
    t('few', fn() => DateTime::createFromFormat('Y'));
    t('many', fn() => DateTime::createFromFormat('Y', '1', null, 4));
    t('type', fn() => DateTime::createFromFormat('Y', '1', 5));
    t('named', fn() => DateTime::createFromFormat(datetime: '2021', format: 'Y')->format('Y'));
    t('spread', fn() => DateTime::createFromFormat(...['Y', '2022'])->format('Y'));
    t('fcc', fn() => array_map(fn($d) => $d->format('Y'), array_map(DateTime::createFromFormat(...), ['Y', 'Y'], ['1999', '2001'])));
    t('fcc class', fn() => get_class((Sub::createFromFormat(...))('Y', '2001')));
    t('partial throws', fn() => DateTime::createFromFormat('Y', boom()));
    t('dynamic', function () { $c = 'Sub'; $m = 'createFromFormat'; return get_class($c::$m('Y', '2001')) . get_class($c::createFromFormat('Y', '2001')) . get_class([$c, $m]('Y', '2001')); });
    t('fixed', fn() => SplFixedArray::fromArray([1, 2])->toArray());
    t('fixed bad', fn() => SplFixedArray::fromArray(['a' => 1]));
    t('enum', fn() => array_map(fn($m) => $m->name, (new ReflectionClass('Str'))->getMethods()));
    t('weak', function () { $o = new stdClass; return WeakReference::create($o)->get() === $o; });
    t('modifiers', fn() => implode(' ', Reflection::getModifierNames(ReflectionMethod::IS_FINAL | ReflectionMethod::IS_PUBLIC)));
    t('not static', fn() => ArrayObject::count());
    t('missing', fn() => ArrayObject::nothing());
    t('parent offsetGet', function () { $a = new Arr(['x' => 1]); return [$a['x'], $a->log, count($a), $a->count()]; });
    t('parent bad', fn() => (new Arr)->bad());
    t('parent missing', fn() => (new Arr)->dead());
    t('fiber', function () { $f = new Fiber(fn() => Fib::go() + 1); $x = $f->start(); $f->resume(8); return [$x, $f->getReturn()]; });
    t('bind', fn() => (new Scoped)->bound()());
    t('from callable', fn() => (new Scoped)->from()());
    t('from callable outside', fn() => Closure::fromCallable([new Scoped, 'hidden']));
    t('temporary', fn() => (new ArrayObject([3, 1, 2]))->getIterator()->count());
    t('case', fn() => (new ArrayObject([3]))->GetIterator()->COUNT());
    t('args', fn() => (new ArrayObject([3]))->offsetExists());
    t('unknown', fn() => (new ArrayObject([3]))->nope());
    t('undefined', fn() => @(new ArrayObject([null => 7]))->offsetGet($nope));
    t('sort', function () { $a = new ArrayObject([3, 1, 2]); $a->uasort(function ($x, $y) { static $n = 0; if (!$n++) { echo (new Exception)->getTraceAsString(), "\n"; echo DateTime::createFromFormat('Y', '2010')->format('Y'), "\n"; } return $x <=> $y; }); return array_values($a->getArrayCopy()); });
    t('generator', function () { $g = (function () { $x = yield 1; echo "got $x\n"; yield 2; })(); return [$g->current(), $g->send('s'), $g->valid()]; });
    t('polymorphic', function () { $r = []; foreach ([new ArrayObject([1]), new ArrayIterator([1, 2]), new SplStack, new Arr([1])] as $o) $r[] = $o->count(); return $r; });
}
set_error_handler(function ($n, $m) { echo $m, "\n"; debug_print_backtrace(); });
t('handler', fn() => DateTime::createFromFormat(null, '1'));
t('warning', fn() => (new ArrayObject([1]))->offsetGet('zip'));
for ($i = 0; $i < 2; $i++) t('by reference', fn() => (new Collator('en_US'))->sort([2, 1]));
