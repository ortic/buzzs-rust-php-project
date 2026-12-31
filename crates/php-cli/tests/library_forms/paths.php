<?php
// dirname() of all forms, and files asked for by paths that are and are not in their shortest form.
foreach (['', '/', '//', '///', '.', '..', 'a', 'a/', 'a//', '/a', '/a/', '//a//', 'a/b', 'a//b', 'a/b/', '/a/b', '/a//b//', '/a/b/c.d', 'a/b/c//d/', "a\0/b", './a', '../a', 'a/..', 'C:\\x\\y', 'http://h/p', '/ä/ö'] as $p) {
    echo str_pad(addcslashes($p, "\0"), 12);
    foreach ([1, 2, 3, 9] as $n) echo ' ', addcslashes(dirname($p, $n), "\0");
    echo ' ', dirname($p) === call_user_func('dirname', $p) ? 'same' : 'DIFFERS', "\n";
}
try { dirname('/a', 0); } catch (ValueError $e) { echo $e->getMessage(), "\n"; }
for ($i = 0; $i < 2; $i++) {
    foreach (['/etc/passwd', '//etc/passwd', '/etc//passwd', '/etc/./passwd', '/etc/../etc/passwd', '/etc/passwd/', '/etc/passwd/.', '/etc/passwd/..', '/etc/', '/etc', '/', '//', '/..', '/.', '/etc/...', '/etc/..passwd', '/etc/passwd.', "/etc/passwd\0", "/etc\0/passwd", "/\0", 'etc/passwd', '/etc/!passwd', '/etc/pass-wd'] as $p) {
        echo addcslashes($p, "\0"), ':';
        foreach (['is_file', 'is_dir', 'file_exists', 'realpath'] as $f) {
            try { echo ' ', json_encode($f === 'is_file' ? is_file($p) : $f($p), JSON_UNESCAPED_SLASHES); } catch (ValueError $e) { echo ' ', $e->getMessage(); }
        }
        echo "\n";
    }
}
$d = sys_get_temp_dir() . '/lf' . getmypid(); mkdir("$d/a b", 0777, true); touch("$d/a b/f.txt"); symlink('a b', "$d/l");
var_dump(is_file("$d/l/f.txt"), substr(realpath("$d/l/f.txt"), -10), realpath("$d/l/../l") === realpath("$d/a b")); unlink("$d/a b/f.txt"); clearstatcache(true);
var_dump(is_file("$d/l/f.txt"), realpath("$d/l/f.txt")); unlink("$d/l"); rmdir("$d/a b"); rmdir($d);
