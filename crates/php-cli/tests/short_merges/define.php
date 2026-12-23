<?php
namespace Space\Sub;
const LOCAL = 1;
function d($n, $v = 1) { echo $n, ' => '; var_dump(\define($n, $v)); }
d('A'); d('A', 2); d('a', 3);
foreach (['true', 'TRUE', 'False', 'null', 'NULL', 'nul', 'truely', 'E_ALL', 'PHP_EOL', '__COMPILER_HALT_OFFSET__', '__compiler_halt_offset__', '', 'with space', '1x', '\\', '\\Lead', 'N\\S\\C', 'n\\s\\C', 'n\\s\\c', 'N\\true', 'Space\\Sub\\LOCAL', 'space\\sub\\LOCAL', 'M_PI', 'abc', 'four', 'fiver'] as $n) d($n);
\var_dump(\defined('A'), \defined('N\\s\\C'), \defined('N\\s\\c'), \constant('n\\S\\C'), \A, \a, LOCAL, \defined('nUll'), \true, \defined('\\Lead'), \defined('Lead'));
for ($i = 0; $i < 300; $i++) { \define('GEN_' . $i, $i); }
\var_dump(\GEN_0, \constant('GEN_299'), \defined('GEN_300'), \define('GEN_17', 0));
print_r(\array_slice(\get_defined_constants(true)['user'], 0, 30));
\set_error_handler(function ($no, $m) { echo "handler: $m\n"; return true; });
d('A', 9);
try { d('C::D'); } catch (\ValueError $e) { echo $e->getMessage(), "\n"; }
