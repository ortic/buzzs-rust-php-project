<?php
// `new` on built-in classes: arguments, failures, abandoned calls.
function t(string $name, callable $f): void {
    echo "-- $name\n";
    try {
        var_dump($f());
    } catch (Throwable $e) {
        echo get_class($e), ': ', $e->getMessage(), ' @', $e->getLine(), "\n", $e->getTraceAsString(), "\n";
        if ($p = $e->getPrevious()) echo 'previous ', $p->getMessage(), "\n";
    }
}
function boom() { throw new LogicException('argument'); }
class Loud extends ArrayIterator { public $n = 1; function __destruct() { echo "~Loud\n"; } }
class LoudZone extends DateTimeZone { function __destruct() { echo "~LoudZone\n"; } }
class Calls extends DateTimeZone {
    function __construct($z) { echo "in\n"; parent::__construct($z); echo "out\n"; }
    function __destruct() { echo "~Calls\n"; }
}
class Own extends Exception { function __destruct() { echo "~Own\n"; } }
class It implements IteratorAggregate { function getIterator(): Iterator { return new ArrayIterator([3, 4]); } }
class Str { function __toString(): string { echo "[str]"; return 'Europe/Zurich'; } }
class BadStr { function __toString(): string { throw new RuntimeException('no string'); } }

for ($i = 0; $i < 2; $i++) {
    t('fine', fn() => (new DateTimeZone('Europe/Zurich'))->getName());
    t('coerced', fn() => (new DateTimeZone(new Str))->getName());
    t('coercion throws', fn() => new LoudZone(new BadStr));
    t('fails', fn() => new DateTimeZone('Nowhere/None'));
    t('subclass fails', fn() => new LoudZone('Nowhere/None'));
    t('subclass fine', fn() => (new LoudZone('UTC'))->getName());
    t('parent fails', fn() => new Calls('Nowhere/None'));
    t('parent caught', function () {
        $c = new Calls('UTC');
        try { $c->__construct('Nowhere/None'); } catch (Exception $e) { echo get_class($e), "\n"; }
        return $c->getName();
    });
    t('explicit call fails', function () {
        $z = new LoudZone('UTC');
        try { $z->__construct('Nowhere/None'); } catch (Exception $e) { echo get_class($e), "\n"; }
        unset($z);
        return 'gone';
    });
    t('too few', fn() => new LoudZone());
    t('too many', fn() => new LoudZone('UTC', 2));
    t('wrong type', fn() => new Loud(5));
    t('named', fn() => (new DateTime(timezone: new DateTimeZone('UTC'), datetime: '2020-01-02'))->format('c'));
    t('unknown named', fn() => new LoudZone(zone: 'UTC'));
    t('spread', fn() => count(new Loud(...[[1, 2, 3]])));
    t('spread named', fn() => (new LoudZone(...['timezone' => 'UTC']))->getName());
    t('abandoned', fn() => new LoudZone(boom()));
    t('abandoned nested', fn() => new Loud([new LoudZone('UTC'), new LoudZone(boom())]));
    t('deprecated null', fn() => new LoudZone(null));
    t('exception', fn() => get_class(new Own('x', 3, new Exception('y'))));
    t('exception bad', fn() => new Own([]));
    t('reflection', fn() => (new ReflectionClass('Loud'))->getShortName());
    t('reflection missing', fn() => new ReflectionClass('Missing'));
    t('reflection method', fn() => (new ReflectionMethod('Loud', 'count'))->class);
    t('reflection function', fn() => (new ReflectionFunction('boom'))->getName());
    t('iterator', fn() => iterator_to_array(new IteratorIterator(new It)));
    t('callback iterator', fn() => iterator_to_array(new CallbackFilterIterator(new ArrayIterator([1, 2, 3]), fn($v) => $v & 1)));
    t('dynamic', function () { $c = 'LoudZone'; return (new $c('Asia/Tokyo'))->getName(); });
    t('unused', function () { new LoudZone('UTC'); new Loud([1]); return 1; });
    t('abstract', fn() => new FilterIterator(new It));
    t('private', fn() => new Closure());
    t('fiber', function () {
        $f = new Fiber(function ($x) { $y = Fiber::suspend(new LoudZone('UTC')); return $x + $y; });
        echo get_class($f->start(1)), "\n"; $f->resume(2);
        return $f->getReturn();
    });
    t('fiber bad', fn() => new Fiber('missing_fn'));
    t('generator', fn() => new Generator());
}
set_error_handler(function ($no, $msg) {
    echo $msg, "\n"; debug_print_backtrace();
    throw new ErrorException($msg);
});
t('handler', fn() => new LoudZone(null));
restore_error_handler();
// The object is a root when only a cycle holds it.
function cycle() { $o = new Loud([]); $o->self = $o; $o->it = new Loud([$o]); }
cycle(); cycle();
echo "collect\n"; gc_collect_cycles(); echo "done\n";
