// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Multi-process opcache integration tests: `pcntl_fork`, `--repeat`
//! deferred restarts, `revalidate_path`, `blacklist_misses`, wasted memory
//! on invalidation, and pre-forked `php -S` workers. Expected outputs match
//! `/usr/bin/php8.5 -d memory_limit=1G`.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

fn php_in(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_php"))
        .current_dir(dir)
        .args(["-n", "-d", "memory_limit=1G"])
        .args(args)
        .output()
        .expect("spawn php")
}

fn temp_dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("php-opcache-mp-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Parent and `pcntl_fork()` child share one SHM segment: hits, misses,
/// keys, invalidations (`wasted_memory`, `timestamp => 0`), and deferred
/// `opcache_reset()` (`restart_pending`, second call returns `false`).
#[test]
fn pcntl_fork_shares_status_invalidation_and_reset() {
    let d = temp_dir("fork");
    std::fs::write(d.join("a.php"), "<?php return 'A1';").unwrap();
    std::fs::write(d.join("b.php"), "<?php return 'B1';").unwrap();
    std::fs::write(d.join("c.php"), "<?php return 'C1';").unwrap();
    let script = d.join("main.php");
    std::fs::write(
        &script,
        r#"<?php
$dir = __DIR__;
$f1 = "$dir/a.php";
$f2 = "$dir/b.php";
$f3 = "$dir/c.php";
function summary($tag, $f1, $f2, $f3) {
    $s = opcache_get_status(true);
    $st = $s['opcache_statistics'];
    $m = $s['memory_usage'];
    echo sprintf(
        "%s: en=%d full=%d pend=%d prog=%d scripts=%d keys=%d maxk=%d hits=%d misses=%d bmiss=%d oom=%d hr=%d mr=%d wasted=%d f1c=%d f2c=%d f3c=%d\n",
        $tag,
        $s['opcache_enabled'] ? 1 : 0,
        $s['cache_full'] ? 1 : 0,
        $s['restart_pending'] ? 1 : 0,
        $s['restart_in_progress'] ? 1 : 0,
        $st['num_cached_scripts'],
        $st['num_cached_keys'],
        $st['max_cached_keys'],
        $st['hits'],
        $st['misses'],
        $st['blacklist_misses'],
        $st['oom_restarts'],
        $st['hash_restarts'],
        $st['manual_restarts'],
        $m['wasted_memory'] > 0 ? 1 : 0,
        opcache_is_script_cached($f1) ? 1 : 0,
        opcache_is_script_cached($f2) ? 1 : 0,
        opcache_is_script_cached($f3) ? 1 : 0
    );
}
chdir($dir);
echo "p_inc_a=", include "a.php", "\n";
summary("P1", $f1, $f2, $f3);
$pid = pcntl_fork();
if ($pid === 0) {
    echo "c_inc_a=", include "a.php", "\n";
    echo "c_inc_b=", include $f2, "\n";
    summary("C1", $f1, $f2, $f3);
    var_dump(opcache_invalidate($f1, true));
    summary("C2", $f1, $f2, $f3);
    exit(0);
}
pcntl_waitpid($pid, $status);
summary("P2", $f1, $f2, $f3);
echo "p_inc_b=", include $f2, "\n";
summary("P3", $f1, $f2, $f3);
$pid2 = pcntl_fork();
if ($pid2 === 0) {
    var_dump(opcache_reset());
    var_dump(opcache_reset());
    exit(0);
}
pcntl_waitpid($pid2, $status2);
echo "p_inc_c=", include $f3, "\n";
summary("P4", $f1, $f2, $f3);
"#,
    )
    .unwrap();

    let out = php_in(
        &d,
        &[
            "-d",
            "opcache.enable_cli=1",
            "-d",
            "opcache.file_update_protection=0",
            "-d",
            "opcache.max_accelerated_files=223",
            script.to_str().unwrap(),
        ],
    );
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let expected = "\
p_inc_a=A1
P1: en=1 full=0 pend=0 prog=0 scripts=2 keys=3 maxk=223 hits=0 misses=2 bmiss=0 oom=0 hr=0 mr=0 wasted=0 f1c=1 f2c=0 f3c=0
c_inc_a=A1
c_inc_b=B1
C1: en=1 full=0 pend=0 prog=0 scripts=3 keys=4 maxk=223 hits=1 misses=3 bmiss=0 oom=0 hr=0 mr=0 wasted=0 f1c=1 f2c=1 f3c=0
bool(true)
C2: en=1 full=0 pend=0 prog=0 scripts=3 keys=4 maxk=223 hits=1 misses=3 bmiss=0 oom=0 hr=0 mr=0 wasted=1 f1c=0 f2c=1 f3c=0
P2: en=1 full=0 pend=0 prog=0 scripts=3 keys=4 maxk=223 hits=1 misses=3 bmiss=0 oom=0 hr=0 mr=0 wasted=1 f1c=0 f2c=1 f3c=0
p_inc_b=B1
P3: en=1 full=0 pend=0 prog=0 scripts=3 keys=4 maxk=223 hits=2 misses=3 bmiss=0 oom=0 hr=0 mr=0 wasted=1 f1c=0 f2c=1 f3c=0
bool(true)
bool(false)
p_inc_c=C1
P4: en=1 full=0 pend=1 prog=0 scripts=3 keys=4 maxk=223 hits=2 misses=4 bmiss=0 oom=0 hr=0 mr=0 wasted=1 f1c=0 f2c=1 f3c=0
";
    assert_eq!(String::from_utf8(out.stdout).unwrap(), expected);
    let _ = std::fs::remove_dir_all(&d);
}

/// `opcache_reset()` defers the restart until the next request's RINIT,
/// resetting hits/misses/wasted memory and incrementing `manual_restarts`.
#[test]
fn repeat_performs_deferred_restart_on_next_request() {
    let d = temp_dir("repeat");
    let script = d.join("rep.php");
    std::fs::write(
        &script,
        r#"<?php
$s = opcache_get_status(false);
$st = $s['opcache_statistics'];
echo sprintf(
    "en=%d pend=%d scripts=%d hits=%d misses=%d mr=%d lrt=%d\n",
    $s['opcache_enabled'] ? 1 : 0,
    $s['restart_pending'] ? 1 : 0,
    $st['num_cached_scripts'],
    $st['hits'],
    $st['misses'],
    $st['manual_restarts'],
    $st['last_restart_time'] > 0 ? 1 : 0
);
if ($st['manual_restarts'] === 0) {
    var_dump(opcache_reset());
}
"#,
    )
    .unwrap();

    let out = php_in(
        &d,
        &[
            "-d",
            "opcache.enable_cli=1",
            "-d",
            "opcache.file_update_protection=0",
            "--repeat",
            "3",
            script.to_str().unwrap(),
        ],
    );
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let expected = "\
Executing for the first time...
en=1 pend=0 scripts=1 hits=0 misses=1 mr=0 lrt=0
bool(true)
Finished execution, repeating...
en=1 pend=0 scripts=1 hits=0 misses=1 mr=1 lrt=1
Finished execution, repeating...
en=1 pend=0 scripts=1 hits=1 misses=1 mr=1 lrt=1
";
    assert_eq!(String::from_utf8(out.stdout).unwrap(), expected);
    let _ = std::fs::remove_dir_all(&d);
}

/// A script a forked child compiled is served to the parent from the
/// segment's bytecode, not compiled again: with `validate_timestamps=0` the
/// parent includes it after the file was deleted, and its function keeps
/// the file name and line numbers. Output as `/usr/bin/php8.5`.
#[test]
fn a_script_compiled_by_a_child_is_served_to_the_parent_from_shm() {
    let d = temp_dir("payload");
    std::fs::write(
        d.join("lib.php"),
        "<?php\nfunction lib_fn() { return \"fn:\" . basename(__FILE__) . \":\" . __LINE__; }\nreturn \"LIB\";\n",
    )
    .unwrap();
    let script = d.join("main.php");
    std::fs::write(
        &script,
        r#"<?php
chdir(__DIR__);
$f = __DIR__ . "/lib.php";
$pid = pcntl_fork();
if ($pid === 0) { echo "child=", (include $f), "\n"; exit(0); }
pcntl_waitpid($pid, $s);
unlink($f);
echo "parent=", (include $f), "\n";
echo function_exists('lib_fn') ? lib_fn() : 'missing', "\n";
$st = opcache_get_status(false)['opcache_statistics'];
echo "hits=", $st['hits'], " misses=", $st['misses'], "\n";
"#,
    )
    .unwrap();

    let out = php_in(
        &d,
        &[
            "-d",
            "opcache.enable_cli=1",
            "-d",
            "opcache.validate_timestamps=0",
            "-d",
            "opcache.file_update_protection=0",
            script.to_str().unwrap(),
        ],
    );
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        "child=LIB\nparent=LIB\nfn:lib.php:2\nhits=1 misses=2\n"
    );
    let _ = std::fs::remove_dir_all(&d);
}

/// `opcache.revalidate_path` controls whether indirect keys are added for
/// relative includes, and `opcache.max_file_size` increments
/// `blacklist_misses` without raising `misses`.
#[test]
fn revalidate_path_keys_and_max_file_size_blacklist_misses() {
    let d = temp_dir("relkeys");
    std::fs::create_dir_all(d.join("d1")).unwrap();
    std::fs::create_dir_all(d.join("d2")).unwrap();
    std::fs::write(d.join("d1/inc.php"), "<?php return 'D1';").unwrap();
    std::fs::write(d.join("d2/inc.php"), "<?php return 'D2';").unwrap();
    std::fs::write(
        d.join("big.php"),
        format!("<?php return '{}';", "x".repeat(1500)),
    )
    .unwrap();
    let script = d.join("main.php");
    std::fs::write(
        &script,
        r#"<?php
$dir = __DIR__;
chdir("$dir/d1");
echo include "inc.php", "\n";
$s1 = opcache_get_status(false)['opcache_statistics'];
chdir("$dir/d2");
echo include "inc.php", "\n";
$s2 = opcache_get_status(false)['opcache_statistics'];
include "$dir/big.php";
$s3 = opcache_get_status(false)['opcache_statistics'];
echo "s1: sc={$s1['num_cached_scripts']} k={$s1['num_cached_keys']} h={$s1['hits']} m={$s1['misses']} bm={$s1['blacklist_misses']}\n";
echo "s2: sc={$s2['num_cached_scripts']} k={$s2['num_cached_keys']} h={$s2['hits']} m={$s2['misses']} bm={$s2['blacklist_misses']}\n";
echo "s3: sc={$s3['num_cached_scripts']} k={$s3['num_cached_keys']} h={$s3['hits']} m={$s3['misses']} bm={$s3['blacklist_misses']}\n";
"#,
    )
    .unwrap();

    for (rv, k1, k2) in [("0", 3, 5), ("1", 2, 3)] {
        let out = php_in(
            &d,
            &[
                "-d",
                "opcache.enable_cli=1",
                "-d",
                "opcache.file_update_protection=0",
                "-d",
                &format!("opcache.revalidate_path={rv}"),
                "-d",
                "opcache.max_file_size=1000",
                script.to_str().unwrap(),
            ],
        );
        assert!(
            out.status.success(),
            "rv={rv} stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let expected = format!(
            "D1\nD2\n\
             s1: sc=2 k={k1} h=0 m=2 bm=0\n\
             s2: sc=3 k={k2} h=0 m=3 bm=0\n\
             s3: sc=3 k={k2} h=0 m=3 bm=1\n"
        );
        assert_eq!(String::from_utf8(out.stdout).unwrap(), expected, "rv={rv}");
    }
    let _ = std::fs::remove_dir_all(&d);
}

fn http_get(port: u16, path: &str) -> String {
    let mut s = TcpStream::connect(("127.0.0.1", port)).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    write!(s, "GET {path} HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n").unwrap();
    let mut buf = String::new();
    s.read_to_string(&mut buf).unwrap();
    buf.split_once("\r\n\r\n")
        .map_or(buf.clone(), |(_, body)| body.to_owned())
}

/// Pre-forked `php -S` workers (`PHP_CLI_SERVER_WORKERS=2`) share the
/// parent's SHM segment across requests: hits, manual restarts, and
/// `num_cached_scripts` accumulate across workers.
#[test]
fn preforked_cli_server_workers_share_opcache_shm() {
    let d = temp_dir("server");
    std::fs::write(
        d.join("status.php"),
        r#"<?php
$st = opcache_get_status(false)['opcache_statistics'];
echo "scripts={$st['num_cached_scripts']} hits={$st['hits']} misses={$st['misses']} mr={$st['manual_restarts']}";
"#,
    )
    .unwrap();
    std::fs::write(
        d.join("reset.php"),
        "<?php echo opcache_reset() ? 'RESET' : 'NO';",
    )
    .unwrap();

    // (Asked of UDP: a TCP listener closed again lives on in a process
    // another test starts meanwhile, until its `exec`, and would answer
    // the wait below.)
    let port = std::net::UdpSocket::bind("127.0.0.1:0")
        .and_then(|s| s.local_addr())
        .unwrap()
        .port();

    let mut child = Command::new(env!("CARGO_BIN_EXE_php"))
        .current_dir(&d)
        .env("PHP_CLI_SERVER_WORKERS", "2")
        .args([
            "-n",
            "-d",
            "memory_limit=1G",
            "-d",
            "opcache.enable=1",
            "-d",
            "opcache.file_update_protection=0",
            "-S",
            &format!("127.0.0.1:{port}"),
            "-t",
            d.to_str().unwrap(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn php -S");

    // Wait for listener.
    let mut ready = false;
    for _ in 0..50 {
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            ready = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(ready, "php -S did not listen in time");

    let r1 = http_get(port, "/status.php");
    assert_eq!(r1, "scripts=1 hits=0 misses=1 mr=0");
    let r2 = http_get(port, "/status.php");
    assert_eq!(r2, "scripts=1 hits=1 misses=1 mr=0");
    let r3 = http_get(port, "/status.php");
    assert_eq!(r3, "scripts=1 hits=2 misses=1 mr=0");
    let rr = http_get(port, "/reset.php");
    assert_eq!(rr, "RESET");
    let r4 = http_get(port, "/status.php");
    assert_eq!(r4, "scripts=1 hits=0 misses=1 mr=1");

    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&d);
}

/// `opcache.preload`: the script runs once at startup; its functions and
/// classes are there in the request and in a `pcntl_fork()` child without
/// including the file, and `preload_statistics` lists them (aliases by
/// their lowercase key, after the classes). Expected output from
/// `/usr/bin/php8.5 -d opcache.enable_cli=1 -d opcache.preload=...`.
#[test]
fn preloaded_declarations_are_visible_to_requests_and_forked_children() {
    let d = temp_dir("preload");
    let pre = d.join("pre.php");
    std::fs::write(
        &pre,
        r"<?php
function preloaded_add(int $a, int $b = 2): int { return $a + $b; }
interface PreShape { const SIDES = 4; public function area(): float; }
class PreSquare implements PreShape { public function area(): float { return 4.0; } }
class_alias('PreSquare', 'PreBox');
",
    )
    .unwrap();
    let main = d.join("main.php");
    std::fs::write(
        &main,
        r#"<?php
$p = opcache_get_status(false)['preload_statistics'];
echo implode(',', array_keys($p)), "\n";
echo is_int($p['memory_consumption']) && $p['memory_consumption'] > 0 ? "mem ok\n" : "mem bad\n";
echo implode(',', $p['functions']), '|', implode(',', $p['classes']), '|', count($p['scripts']), "\n";
echo preloaded_add(1), ' ', (new PreBox)->area(), ' ', PreShape::SIDES, "\n";
$pid = pcntl_fork();
if ($pid === 0) {
    echo 'child ', preloaded_add(5, 5), ' ', (new PreSquare) instanceof PreShape ? 'y' : 'n', "\n";
    exit(0);
}
pcntl_waitpid($pid, $s);
echo 'parent ', function_exists('preloaded_add') ? 'y' : 'n', "\n";
"#,
    )
    .unwrap();
    let out = php_in(
        &d,
        &[
            "-d",
            "opcache.enable_cli=1",
            "-d",
            &format!("opcache.preload={}", pre.display()),
            main.to_str().unwrap(),
        ],
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "memory_consumption,functions,classes,scripts\nmem ok\n\
         preloaded_add|PreShape,PreSquare,prebox|1\n3 4 4\nchild 10 y\nparent y\n",
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let _ = std::fs::remove_dir_all(&d);
}

/// `opcache.memory_consumption`, `max_accelerated_files` and
/// `max_wasted_percentage` are read with C `atoi()` by php-src's handlers:
/// a quantity suffix is ignored, without a warning. `256M` once asked for
/// a 256 TiB segment and stopped every run (the COMMUNITY CI job's ini).
#[test]
fn atoi_inis_ignore_a_quantity_suffix() {
    let d = temp_dir("atoi");
    let out = php_in(
        &d,
        &[
            "-d",
            "opcache.enable_cli=1",
            "-d",
            "opcache.memory_consumption=256M",
            "-d",
            "opcache.max_accelerated_files=4000M",
            "-d",
            "opcache.max_wasted_percentage=10M",
            "-r",
            r#"$c = opcache_get_configuration()["directives"];
var_dump($c["opcache.memory_consumption"], $c["opcache.max_accelerated_files"],
    $c["opcache.max_wasted_percentage"], opcache_get_status(false)["opcache_enabled"]);"#,
        ],
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "int(268435456)\nint(4000)\nfloat(0.1)\nbool(true)\n"
    );
    assert!(
        out.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let _ = std::fs::remove_dir_all(&d);
}
