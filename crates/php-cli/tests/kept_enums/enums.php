<?php
enum Suit: string
{
    case Hearts = 'H';
    case Spades = 'S';

    const DEFAULT = self::Spades;

    public static function of(string $letter): ?self
    {
        return self::tryFrom($letter);
    }
}

enum Level: int
{
    case Low = LOW;
    case High = HIGH;
}

enum Plain
{
    case One;
    case Two;
}

function levels(): void
{
    foreach ([
        fn() => Level::High,
        fn() => Level::from(LOW),
        fn() => Level::tryFrom(99),
        fn() => Level::cases(),
        fn() => Level::Low,
    ] as $read) {
        try {
            $r = $read();
            echo is_array($r) ? count($r) . ' cases' : ($r?->name ?? 'none'), "\n";
        } catch (Error $e) {
            echo $e::class, ': ', $e->getMessage(), "\n";
        }
    }
}

function suits(): void
{
    for ($i = 0; $i < 2; $i++) {
        $s = Suit::Hearts;
        echo $s->value, Suit::DEFAULT->value, Suit::of('S')?->name, Suit::of('x')?->name ?? '-', ' ';
        var_dump($s === Suit::Hearts, $s === Suit::from('H'), Plain::Two, Plain::One === Plain::cases()[0]);
    }
}
