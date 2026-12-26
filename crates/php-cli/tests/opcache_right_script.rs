// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! A file name leads to that file's code, whatever the lookup before it left
//! behind in opcache: processes that fill the cache at the same time, an
//! include that found nothing before a script no include loads.
//! Expected: `/usr/bin/php8.5` with the same options.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

const OPCACHE: [&str; 6] = [
    "-d",
    "opcache.enable=1",
    "-d",
    "opcache.enable_cli=1",
    "-d",
    "opcache.file_update_protection=0",
];

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let d = std::env::temp_dir().join(format!("right-script-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("sub")).expect("make a folder");
        Self(d)
    }

    fn write(&self, name: &str, text: &str) {
        std::fs::write(self.0.join(name), text).expect("write a script");
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn run(dir: &Path, options: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_php"))
        .current_dir(dir)
        .args(["-n", "-d", "memory_limit=1G"])
        .args(OPCACHE)
        .args(options)
        .arg("main.php")
        .output()
        .expect("run php");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Four processes include the same files in the same order, by a name with
/// `/../` in it as composer's: each often finds a script another one has
/// just added to the segment, whose bytecode is not there yet. Such a script
/// is compiled again; its id once stayed behind when the bytecode came
/// before that compile, and the next file was kept as this script.
#[test]
fn processes_filling_the_cache_together_get_the_right_files() {
    let d = Dir::new("together");
    d.write(
        "main.php",
        r#"<?php
$n = 300;
for ($i = 0; $i < $n; $i++) {
    $body = "\$x = [];\n";
    for ($k = 0; $k < 60; $k++) $body .= "\$x[] = strlen('abc$k') + $k * count(\$x);\n";
    file_put_contents(__DIR__ . "/f$i.php", "<?php\n{$body}return $i;\n");
}
for ($round = 0; $round < 3; $round++) {
    $go = microtime(true) + 0.02;
    $pids = [];
    for ($c = 0; $c < 4; $c++) {
        $pid = pcntl_fork();
        if ($pid === 0) {
            while (microtime(true) < $go);
            $bad = 0;
            for ($twice = 0; $twice < 2; $twice++)
                for ($i = $round * 100; $i < $round * 100 + 100; $i++)
                    if ((include __DIR__ . "/sub/../f$i.php") !== $i) $bad++;
            exit($bad);
        }
        $pids[] = $pid;
    }
    foreach ($pids as $pid) {
        pcntl_waitpid($pid, $s);
        echo pcntl_wifexited($s) ? pcntl_wexitstatus($s) : 'signal', ' ';
    }
}
"#,
    );
    assert_eq!(run(&d.0, &[]), "0 ".repeat(12));
}

/// The same without the race: the bytecode in the segment is of other
/// compile settings (`zend.assertions`), and the file is gone when it would
/// be compiled again. The file included next is not kept as that script.
#[test]
fn a_script_gone_before_its_compile_does_not_become_the_next_one() {
    let d = Dir::new("gone");
    d.write("x.php", "<?php return 'X';");
    d.write("y.php", "<?php return 'Y';");
    d.write(
        "main.php",
        r#"<?php
$pid = pcntl_fork();
if ($pid === 0) { ini_set('zend.assertions', 0); include __DIR__ . '/x.php'; exit(0); }
pcntl_waitpid($pid, $s);
unlink(__DIR__ . '/x.php');
@include __DIR__ . '/x.php';
echo include __DIR__ . '/y.php';
file_put_contents(__DIR__ . '/x.php', "<?php return 'X';");
echo include __DIR__ . '/x.php', include __DIR__ . '/y.php', "\n";
"#,
    );
    assert_eq!(run(&d.0, &["-d", "opcache.validate_timestamps=0"]), "YXY\n");
}

/// An include that finds nothing leaves no name for a script loaded after it
/// other than by an include: `opcache_compile_file()`, `spl_autoload()`.
#[test]
fn a_name_that_found_nothing_does_not_lead_to_the_next_script() {
    let d = Dir::new("nothing");
    d.write("lib.php", "<?php return 'LIB';");
    d.write("foo.php", "<?php class Foo {} return 'FOO';");
    d.write(
        "main.php",
        r#"<?php
set_include_path(__DIR__);
var_dump(@include __DIR__ . '/sub/../none.php');
var_dump(opcache_compile_file(__DIR__ . '/lib.php'));
var_dump(@include __DIR__ . '/sub/../none.php');
var_dump(@include 'none2.php');
spl_autoload_register();
var_dump(class_exists('Foo'));
var_dump(@include 'none2.php');
var_dump(include 'lib.php');
"#,
    );
    assert_eq!(
        run(&d.0, &[]),
        "bool(false)\nbool(true)\nbool(false)\nbool(false)\nbool(true)\nbool(false)\n\
         string(3) \"LIB\"\n"
    );
}

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn get(port: u16, path: &str) -> String {
    let mut s = TcpStream::connect(("127.0.0.1", port)).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(60)))
        .expect("timeout");
    write!(
        s,
        "GET {path} HTTP/1.1\r\nHost: a\r\nConnection: close\r\n\r\n"
    )
    .expect("send");
    let mut out = Vec::new();
    s.read_to_end(&mut out).expect("read");
    let text = String::from_utf8_lossy(&out).into_owned();
    text.split_once("\r\n\r\n")
        .map_or(String::new(), |(_, b)| b.to_owned())
}

/// The main script after an `auto_prepend_file` whose optional include found
/// nothing: later requests once ran the main script for that include.
#[test]
fn an_optional_include_of_a_prepended_file_does_not_become_the_main_script() {
    let d = Dir::new("prepend");
    d.write(
        "prepend.php",
        "<?php echo var_export(@include __DIR__ . '/sub/../local.php', true), \
         var_export(@include 'local2.php', true), ' ';",
    );
    d.write("a.php", "<?php echo 'a'; return 'A';");
    d.write("b.php", "<?php echo 'b'; return 'B';");
    let mut child = Command::new(env!("CARGO_BIN_EXE_php"))
        .arg("-n")
        .args(OPCACHE)
        .arg("-d")
        .arg(format!(
            "auto_prepend_file={}",
            d.0.join("prepend.php").display()
        ))
        .args(["-S", "127.0.0.1:0", "-t"])
        .arg(&d.0)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run the server");
    // The server picks the port and names it.
    let mut lines = BufReader::new(child.stderr.take().expect("stderr")).lines();
    let _server = Server(child);
    let banner = lines.next().expect("a banner").expect("UTF-8");
    let port: u16 = banner
        .rsplit(':')
        .next()
        .and_then(|s| s.strip_suffix(") started"))
        .and_then(|s| s.parse().ok())
        .expect("a port");
    std::thread::spawn(move || lines.for_each(drop));
    let pages: Vec<String> = ["/a.php", "/a.php", "/b.php", "/a.php"]
        .iter()
        .map(|p| get(port, p))
        .collect();
    assert_eq!(
        pages,
        [
            "falsefalse a",
            "falsefalse a",
            "falsefalse b",
            "falsefalse a"
        ]
    );
}
