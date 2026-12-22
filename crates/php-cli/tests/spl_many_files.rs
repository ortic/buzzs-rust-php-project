// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! `SplFileObject` & co. between calls: which stream resources a program
//! sees, and that keeping many file objects does not slow down each call.
//! Expected output: `/usr/bin/php8.5 -n`.

use std::io::Write;
use std::process::{Command, Stdio};

fn check(src: &str, expected: &str) {
    for hot in ["1000", "1"] {
        let mut p = Command::new(env!("CARGO_BIN_EXE_php"))
            .args(["-n", "-d", "memory_limit=1G"])
            .env("BUZZS_JIT_HOT", hot)
            .env("LC_ALL", "C.UTF-8")
            .env_remove("LANGUAGE")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("run php");
        let mut stdin = p.stdin.take().expect("stdin");
        stdin.write_all(src.as_bytes()).expect("write the script");
        drop(stdin);
        let out = p.wait_with_output().expect("wait for php");
        let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&out.stderr));
        assert_eq!(text, expected, "BUZZS_JIT_HOT={hot}");
    }
}

#[test]
fn streams_are_listed_while_their_objects_live() {
    check(
        r##"<?php
$d = sys_get_temp_dir() . '/spl_many_' . getmypid();
mkdir($d);
foreach (['a', 'b', 'c'] as $n) file_put_contents("$d/$n", "$n 1\n$n 2\n$n 3\n");
function streams() { $n = 0; foreach (get_resources('stream') as $r) $n++; return $n; }
$base = streams();
$o = [];
foreach (['a', 'b', 'c'] as $n) $o[] = new SplFileObject("$d/$n");
echo streams() - $base, "\n";
foreach ($o as $f) { $f->fgets(); }
foreach ($o as $f) { echo $f->fgets(); }
unset($o[1]); unset($f);
$f = null;
echo streams() - $base, "\n";
$it = new DirectoryIterator($d);
echo streams() - $base, "\n";
$c = clone $it;
echo streams() - $base, "\n";
$n = 0; foreach ($c as $x) if (!$x->isDot()) $n++;
echo $n, "\n";
$it->rewind(); $names = [];
while ($it->valid()) { if ($it->isFile()) { $g = $it->openFile(); $names[] = streams() - $base; $o[] = $g; } $it->next(); }
echo count($names), " ", streams() - $base, "\n";
$m = new MultipleIterator();
foreach ($o as $g) { $g->rewind(); $m->attachIterator($g); }
foreach ($m as $row) echo count(array_filter($row)), "\n";
$all = [];
foreach (new RecursiveIteratorIterator(new RecursiveDirectoryIterator($d, FilesystemIterator::SKIP_DOTS)) as $k => $f) $all[] = $f;
echo count($all), " ", streams() - $base, "\n";
unset($o, $m, $g, $it, $c, $x, $row);
echo streams() - $base, "\n";
array_map('unlink', glob("$d/*")); rmdir($d);
"##,
        r##"3
a 2
b 2
c 2
2
3
4
3
3 7
5
5
5
0
3 7
0
"##,
    );
}

/// Every step of an iterator used to visit all live file objects, so a walk
/// that kept its objects took quadratic time.
#[test]
fn keeping_file_objects_does_not_slow_down_a_walk() {
    check(
        r##"<?php
$d = sys_get_temp_dir() . '/spl_walk_' . getmypid();
mkdir($d);
touch("$d/a");
$keep = [];
for ($i = 0; $i < 40000; $i++) $keep[] = new SplFileInfo("$d/a");
$it = new DirectoryIterator($d);
$t = hrtime(true);
for ($i = 0; $i < 5000; $i++) { $it->rewind(); $it->valid(); }
echo (hrtime(true) - $t) / 1e9 < 20 ? "ok" : "slow", "\n";
unlink("$d/a");
rmdir($d);
"##,
        "ok\n",
    );
}
