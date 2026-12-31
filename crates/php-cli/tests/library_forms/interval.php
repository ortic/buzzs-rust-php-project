<?php
// The properties an interval answers for, read at places that see intervals and other objects by turns.
class Own extends DateInterval { public $own = 'own'; public function __construct(bool $made = true) { if ($made) parent::__construct('P1Y2M3DT4H5M6S'); } }
class Magic extends DateInterval { public function __construct(bool $made = true) { if ($made) parent::__construct('P9Y'); }
    public function __get($n) { return "get $n"; } public function __isset($n) { echo "isset $n\n"; return true; } }
class Redeclared extends DateInterval { public $y = 'declared'; public int $weeks = 7; }
class Plain { public $y = 'py'; public $m = 'pm'; public $d; public $f = 1; public $days = 'pdays'; public $invert = []; }
set_error_handler(function ($n, $m) { echo "  [$m]\n"; return true; });
function all(object $o): void {
    var_dump($o->y, $o->m, $o->d, $o->f, $o->days, $o->invert);
    var_dump(isset($o->y), isset($o->days), isset($o->d), empty($o->invert), $o->y ?? 'none', $o?->m, $o->days ?? 'none');
    foreach (['y', 'h', 'i', 's', 'f', 'days', 'invert', 'own', 'weeks', 'Y'] as $n) { echo $n, '='; var_dump($o->$n ?? 'none'); }
}
$diff = (new DateTime('2026-01-31 10:00:00.25'))->diff(new DateTime('2024-12-30 09:59:59')); // inverted, with days
foreach ([new DateInterval('P1Y2M10DT3H'), $diff, new Own, new Plain, new Own(false), new Magic, new Magic(false), new Redeclared('P5Y'), DateInterval::createFromDateString('3 weeks ago'), clone $diff] as $o) {
    echo '== ', $o::class, "\n"; all($o);
}
$iv = new DateInterval('P1D');
for ($i = 0; $i < 5; $i++) { $iv->d = $i * 2; $iv->f = $i / 8; $iv->invert = $i; $iv->y += $i; $sum[] = $iv->d + $iv->f + $iv->invert + $iv->y; }
var_dump($sum, $iv->d++, ++$iv->d, $iv->d);
$iv->added = 5; var_dump($iv->added, $iv->from_string, $iv->nothing);
$r = &$iv->y; $r = 77; var_dump($iv->y, $r);
var_dump($iv->y->z ?? 'no', $iv->y[0] ?? 'no'); unset($iv->y); var_dump($iv->y);
$bound = Closure::bind(fn() => [$this->y, $this->days, $this->own], new Own, Own::class); var_dump($bound());
