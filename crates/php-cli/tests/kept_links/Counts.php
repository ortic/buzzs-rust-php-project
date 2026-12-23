<?php
trait Counts { private static int $c = 0; public function count(): int { static $calls = 10; self::$c += 2; return self::$c + $calls++; } }
