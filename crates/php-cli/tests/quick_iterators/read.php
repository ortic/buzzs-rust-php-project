<?php
// Whole files, parts of them, and what is no regular file.

$d = sys_get_temp_dir() . '/quick_read_' . getmypid();
ob_start(fn($s) => str_replace($d, 'DIR', $s));
mkdir("$d/a", 0777, true);
register_shutdown_function(fn() => exec('rm -rf ' . escapeshellarg($d)));
$f = "$d/f";
file_put_contents($f, $s = implode(',', range(1, 9000)));
symlink($f, "$d/a/l");
touch("$d/empty");
foreach ([$f, "$d/a/l", "$d/a/../f", "$d//a/./l", "file://$f", "$d/none/../f"] as $p) {
    echo md5(file_get_contents($p)) === md5($s) ? 'all ' : 'other ';
}
echo "\n";
var_dump(file_get_contents("$d/empty"), file_get_contents($f, length: 0), file_get_contents($f, length: 5), file_get_contents($f, false, null, 0, 1));
var_dump(strlen(file_get_contents($f, length: 40000)), strlen(file_get_contents($f, length: strlen($s))), strlen(file_get_contents($f, length: strlen($s) + 1)));
var_dump(file_get_contents($f, false, null, 3, 6), substr(file_get_contents($f, offset: -4), 0));
var_dump(@file_get_contents("$d/none"), @file_get_contents("$f/"), @file_get_contents("$d/a"));
echo preg_match("/^file_get_contents\\(\\): Read of (\\d+) bytes failed with errno=21 Is a directory$/", error_get_last()["message"] ?? "", $m), " ", $m[1] - filesize("$d/a"), "\n";
try { file_get_contents($f, length: -1); } catch (ValueError $e) { echo $e->getMessage(), "\n"; }
try { file_get_contents("$f\0"); } catch (ValueError $e) { echo $e->getMessage(), "\n"; }
try { file_get_contents(''); } catch (ValueError $e) { echo $e->getMessage(), "\n"; }
$n = (int) fopen($f, 'r');
file_get_contents($f);
file_get_contents($f, length: 3);
file_get_contents("$d/empty");
echo (int) fopen($f, 'r') - $n, "\n";
var_dump(strlen(file_get_contents('/proc/self/status')) > 100, strlen(file_get_contents('/dev/zero', length: 20000)), file_get_contents('/dev/null'));
exec('mkfifo ' . escapeshellarg("$d/p") . ' && (echo from the pipe > ' . escapeshellarg("$d/p") . ') > /dev/null 2>&1 &');
while (!file_exists("$d/p")) { usleep(1000); clearstatcache(); }
var_dump(file_get_contents("$d/p"));
clearstatcache(true);
file_get_contents("$d/a/l");
var_dump(isset(realpath_cache_get()[$f]));
filesize($f);
file_put_contents($f, 'x');
file_get_contents($f);
var_dump(filesize($f));
$a = ['a' => ['x' => 1, 'y' => [1, 2]], 'b' => 2, 5 => 'five', 'n' => null];
$r = 7;
$b = ['a' => ['y' => ['z'], 'w' => 1], 'b' => ['now' => 'array'], 5 => null, 'r' => &$r];
$c = ['a' => 'gone', 'b' => ['now' => 'more', 'and' => []]];
echo json_encode([array_replace_recursive($a, $b), array_replace_recursive($a, $b, $c), array_replace_recursive($c, $a), array_replace_recursive([1, 2, 3], [1 => 'b', 7 => 'h']), $a]), "\n";
$z = array_replace_recursive($a, $b); $z['r'] = 8; echo $r, "\n";
