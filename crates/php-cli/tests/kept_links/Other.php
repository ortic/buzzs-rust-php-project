<?php
class Other extends Base
{
    public static int $made = 0;
    public function __construct() { self::$made++; }
}
