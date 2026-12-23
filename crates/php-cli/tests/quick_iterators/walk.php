<?php
// A tree with a directory, a file, a link to each and a dangling one.
$d = sys_get_temp_dir() . '/quick_iterators_' . getmypid();
ob_start(fn($s) => str_replace($d, 'DIR', $s));
set_error_handler(function ($n, $m) { if (error_reporting() & $n) echo "[$m]\n"; });
mkdir("$d/a/b", 0777, true);
mkdir("$d/c.php");
touch("$d/one.php");
file_put_contents("$d/a/two.php", 'four');
touch("$d/a/b/three.txt");
touch("$d/a/b/0");
symlink("$d/a", "$d/link");
symlink("$d/one.php", "$d/link.php");
symlink("$d/none", "$d/dangling");

function plain($v) { global $d; return is_string($v) ? str_replace($d, '', $v) : $v; }
function names($it, $d) {
    $r = [];
    foreach ($it as $k => $v) {
        $r[] = str_replace($d, '', $k) . ' ' . (is_object($v) ? get_class($v) . ':' . str_replace($d, '', (string) $v) : json_encode(plain($v)));
    }
    sort($r);
    echo implode("\n", $r), "\n--\n";
}
$walk = fn($flags = 0) => new RecursiveIteratorIterator(new RecursiveDirectoryIterator($d, $flags));
names($walk(), $d);
names($walk(FilesystemIterator::SKIP_DOTS), $d);
names($walk(FilesystemIterator::SKIP_DOTS | FilesystemIterator::FOLLOW_SYMLINKS), $d);
names(new RegexIterator($walk(), '/\.php$/'), $d);
names(new RegexIterator($walk(), '/\.php$/', RegexIterator::MATCH, RegexIterator::USE_KEY), $d);
names(new RegexIterator($walk(), '/\.php$/', RegexIterator::MATCH, RegexIterator::INVERT_MATCH), $d);
names(new RegexIterator($walk(FilesystemIterator::CURRENT_AS_PATHNAME), '/\.php$/'), $d);
names(new RegexIterator($walk(FilesystemIterator::CURRENT_AS_SELF | FilesystemIterator::SKIP_DOTS), '/t/'), $d);
echo count(iterator_to_array(new RegexIterator($walk(), '/^.+\.php$/i'))), "\n";

foreach (new RecursiveDirectoryIterator($d, FilesystemIterator::SKIP_DOTS) as $k => $v) {
    $l[basename($k)] = $v->isDir();
}
ksort($l);
var_dump($l);
$it = new RecursiveDirectoryIterator($d, FilesystemIterator::SKIP_DOTS);
$l = [];
for (; $it->valid(); $it->next()) {
    $l[$it->getFilename()] = [$it->hasChildren(), $it->hasChildren(true), str_replace($d, '', $it->getPathname()), plain((string) $it)];
}
ksort($l);
echo json_encode($l), "\n";
var_dump($it->hasChildren());
try { $it->hasChildren([]); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
$g = new GlobIterator("$d/*.php");
foreach ($g as $k => $v) echo str_replace($d, '', "$k $v {$v->getPathname()} {$g->getPathname()}"), "\n";

// The stat functions: what is there, what is not, and what they cache.
$f = "$d/a/two.php";
var_dump(filesize($f), is_file($f), is_dir($f), is_dir($d), file_exists($f), is_readable($f), is_writable("$d/x"), is_executable($f));
var_dump(is_file("$d/link.php"), is_dir("$d/link"), file_exists("$d/dangling"), is_link("$d/dangling"));
file_put_contents($f, 'longer than before');
var_dump(filesize($f));
clearstatcache();
var_dump(filesize($f), filemtime($f) === stat($f)['mtime']);
unlink($f);
var_dump(file_exists($f), is_file($f), @filesize($f), @filemtime($f));
// (Before `open_basedir` closes the rest: the tree goes at the end.)
register_shutdown_function(fn() => exec('rm -rf ' . escapeshellarg($d)));
ini_set('open_basedir', "$d/a");
var_dump(is_dir("$d/a"), is_dir("$d/c.php"), file_exists("$d/one.php"));
ini_restore('open_basedir');
