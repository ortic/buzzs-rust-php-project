<?php
// The values of Level's cases are the request's: other ones, the same twice,
// or of the wrong type.
$v = (int) $_GET['v'];
define('LOW', [1 => 1, 2 => 7, 3 => 10, 4 => 1][$v]);
define('HIGH', [1 => 2, 2 => 7, 3 => 20, 4 => 'x'][$v]);
require __DIR__ . '/enums.php';
if ($_GET['n'] % 2 === 0) {
    echo count(Level::cases()), ' ', count(Suit::cases()), "\n";
}
levels();
suits();
levels();
