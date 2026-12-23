<?php
$d = sys_get_temp_dir() . '/short_merges_' . getmypid(); mkdir($d); chdir($d);
file_put_contents("$d/f", 'hello'); chmod("$d/f", 0640); touch("$d/f", 1000000000, 1100000000); symlink("$d/f", "$d/l"); symlink("$d/none", "$d/broken");
$long = $d . str_repeat('/.', 150) . '/f'; $edge = $d . str_repeat('/', 255 - strlen($d) - 1) . 'f'; $edge2 = $d . str_repeat('/', 256 - strlen($d) - 1) . 'f';
$paths = ['file' => "$d/f", 'relative' => 'f', 'dir' => $d, 'link' => "$d/l", 'broken' => "$d/broken", 'none' => "$d/none", 'long' => $long, '255' => $edge, '256' => $edge2, 'empty' => '', 'under a file' => "$d/f/x", 'url' => "file://$d/f", 'too long' => '/' . str_repeat('x', 300)];
$clean = fn($s) => str_replace([$d, str_repeat('x', 300)], ['DIR', 'XXX'], preg_replace('~DIR/+~', 'DIR/', str_replace($d, 'DIR', $s)));
set_error_handler(function ($n, $m) use ($clean) { echo '  ', $clean($m), "\n"; return true; });
foreach ($paths as $name => $p) {
    echo $name, ":\n";
    foreach (['file_exists', 'is_file', 'is_dir', 'is_link', 'is_readable', 'is_writable', 'is_executable', 'filesize', 'filemtime', 'fileatime', 'fileperms', 'filetype'] as $f) {
        if (is_dir($p) && preg_match('/size|time/', $f)) continue;
        echo ' ', $f, '=', json_encode(in_array($f, ['fileperms']) ? decoct((int) $f($p)) : $f($p)), "\n";
    }
    $d = $GLOBALS["d"]; $s = @stat($p); echo '  stat ', $s ? (is_dir($p) ? '' : "$s[size] $s[mtime] $s[nlink] ") . ($s['ino'] === fileinode($p) ? 'same' : 'other') . ' ' . ($s['uid'] === fileowner($d) ? 'mine' : '') : 'false', "\n";
}
// (php-src master: 8.5 answers false, with a warning for the last two.)
foreach (['file_exists', 'is_file', 'filemtime', 'filesize'] as $f) try { var_dump($f("a\0b")); } catch (ValueError $e) { echo $e->getMessage(), "\n"; }
var_dump(filesize("$d/f")); file_put_contents("$d/f", 'longer text'); var_dump(filesize("$d/f")); clearstatcache(); var_dump(filesize("$d/f"));
class P { public $s; function __toString() { return $this->s; } } $o = new P; $o->s = "$d/f"; var_dump(is_file($o), filesize($o));
foreach (['l', 'broken', 'f'] as $f) unlink("$d/$f"); var_dump(file_exists("$d/f"), is_file("$d/f")); chdir('/'); rmdir($d); var_dump(is_dir($d));
