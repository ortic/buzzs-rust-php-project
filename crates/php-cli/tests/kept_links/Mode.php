<?php
enum Mode: string
{
    case Fast = 'f';
    case Slow = self::PRE . 'low';
    const PRE = 's';
    const DEFAULT = self::Slow;
    public static function pick(): self { static $n = 0; $n++; return $n > 1 ? self::Fast : self::DEFAULT; }
}
