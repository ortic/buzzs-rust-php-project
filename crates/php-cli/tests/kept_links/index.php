<?php
$log = [];
spl_autoload_register(function (string $c) use (&$log): void {
    $log[] = $c;
    $f = __DIR__ . '/' . ucfirst($c) . '.php';
    if (is_file($f)) {
        require $f;
    }
});
if (isset($_GET['first'])) {
    class_exists($_GET['first']);
}
if (isset($_GET['throw'])) {
    spl_autoload_register(fn ($c) => $c === 'Result' ? throw new Exception("no $c") : null, true, true);
}
$make = fn () => new class(3) extends Wide implements Countable {
    public static int $n = 0;
    public function __construct(private int $k) { parent::__construct(); self::$n += $k; }
    public function count(): int { return self::$n; }
};
$s = new Square();
var_dump($s->join(new Other()), $s->join(Unit::Two, Mode::pick()), Square::$all, Square::SIDE, Mode::pick(), Mode::tryFrom('slow'));
echo count($make()), count($make()), ' ', Other::$made, "\n";
var_dump(Mode::cases(), Unit::cases() === [Unit::One, Unit::Two]);
echo implode(' ', $log), "\n";
if (isset($_GET['cycle'])) {
    var_dump((new Tree())->next());
}
$user = array_filter(get_declared_classes(), fn ($c) => !(new ReflectionClass($c))->isInternal());
echo str_replace(["\0", __DIR__], ['|', ''], implode(' ', $user)), "\n";
