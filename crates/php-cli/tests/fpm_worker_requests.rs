// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Requests one after the other on one `php-fpm` worker, over `FastCGI`:
//! what a request leaves behind must not show in the next, on a connection
//! of its own or a kept one, in one piece or in many.
//!
//! The expected answers are those of C's php-fpm 8.5.4; the tests run
//! against it with `PHP_FPM_ORACLE=<php-fpm8.5>` (the ones about the watch
//! of the connection, which php-src does not have, are skipped then).

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const BEGIN: u8 = 1;
const ABORT: u8 = 2;
const END: u8 = 3;
const PARAMS: u8 = 4;
const STDIN: u8 = 5;
const STDOUT: u8 = 6;

fn oracle() -> Option<String> {
    std::env::var("PHP_FPM_ORACLE").ok()
}

/// A php-fpm master with one worker, its directory and socket.
struct Fpm {
    child: Child,
    dir: PathBuf,
    socket: PathBuf,
    clock: std::cell::Cell<u64>,
}

/// `close_range()` marks the descriptors close-on-exec.
const CLOSE_RANGE_CLOEXEC: i32 = 4;

extern "C" {
    fn close_range(first: u32, last: u32, flags: i32) -> i32;
}

impl Fpm {
    fn start(tag: &str, ini: &[&str]) -> Fpm {
        Fpm::with_workers(1, tag, ini)
    }

    fn with_workers(workers: u32, tag: &str, ini: &[&str]) -> Fpm {
        Fpm::with_env(workers, tag, ini, &[])
    }

    fn with_env(workers: u32, tag: &str, ini: &[&str], env: &[(&str, &str)]) -> Fpm {
        let dir = std::env::temp_dir().join(format!("fpmw-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dir = std::fs::canonicalize(dir).unwrap();
        let socket = dir.join("s");
        std::fs::write(
            dir.join("conf"),
            format!(
                "[global]\ndaemonize = no\nerror_log = {0}/log\n[www]\nlisten = {0}/s\npm = static\n\
                 pm.max_children = {workers}\nclear_env = no\nchdir = /\n",
                dir.display()
            ),
        )
        .unwrap();
        let mut c = match oracle() {
            Some(bin) => Command::new(bin),
            None => Command::new(env!("CARGO_BIN_EXE_php")),
        };
        c.arg0("php-fpm").args(["-n", "-F", "-O", "-y"]);
        c.arg(dir.join("conf"));
        for i in ["memory_limit=1G", "opcache.enable=1"].iter().chain(ini) {
            c.args(["-d", i]);
        }
        // Sockets and pipes the tests beside this one have open are not to
        // stay open in php-fpm: they wait for each other's ends.
        // SAFETY: between fork and exec, one system call.
        unsafe {
            c.pre_exec(|| {
                close_range(3, u32::MAX, CLOSE_RANGE_CLOEXEC);
                Ok(())
            });
        }
        let child = c
            .env_remove("STATE_X")
            .envs(env.iter().copied())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let fpm = Fpm {
            child,
            dir,
            socket,
            clock: std::cell::Cell::new(0),
        };
        let deadline = Instant::now() + Duration::from_secs(20);
        // The master listens before it forks the worker.
        while UnixStream::connect(&fpm.socket).is_err() || fpm.worker() == 0 {
            assert!(Instant::now() < deadline, "php-fpm did not start");
            std::thread::sleep(Duration::from_millis(30));
        }
        fpm
    }

    fn write(&self, name: &str, text: &str) -> PathBuf {
        let p = self.dir.join(name);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, text).unwrap();
        // Each file a second later than the one before it: a script's age is
        // told in seconds.
        let at = self.clock.get() + 1;
        self.clock.set(at);
        let at = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + at);
        std::fs::File::options()
            .append(true)
            .open(&p)
            .and_then(|f| f.set_modified(at))
            .unwrap();
        p
    }

    fn connect(&self) -> UnixStream {
        let s = UnixStream::connect(&self.socket).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        s
    }

    /// One request on a connection of its own: the body of the answer.
    fn get(&self, script: &Path, params: &[(&str, &str)]) -> String {
        let mut s = self.connect();
        s.write_all(&request(1, false, script, params, b""))
            .unwrap();
        answer(&mut s, 1).1
    }

    /// Another worker in the first one's place: of the scripts it has only
    /// what the shared segment holds.
    fn next_worker(&self) {
        let old = self.worker();
        let _ = Command::new("kill")
            .args(["-QUIT", &old.to_string()])
            .status();
        let deadline = Instant::now() + Duration::from_secs(20);
        while [old, 0].contains(&self.worker()) {
            assert!(Instant::now() < deadline, "no other worker");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Waits until a script made the file `name`.
    fn wait_for(&self, name: &str) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !self.dir.join(name).exists() {
            assert!(Instant::now() < deadline, "no {name}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// The worker's process.
    fn worker(&self) -> u32 {
        let pid = self.child.id();
        let list = std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children"));
        let list = list.unwrap_or_default();
        list.split_whitespace()
            .next()
            .map_or(0, |p| p.parse().unwrap())
    }
}

impl Drop for Fpm {
    fn drop(&mut self) {
        let _ = Command::new("kill")
            .arg(self.child.id().to_string())
            .status();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn record(kind: u8, id: u8, content: &[u8]) -> Vec<u8> {
    let pad = content.len().wrapping_neg() % 8;
    let len = u16::try_from(content.len()).unwrap().to_be_bytes();
    let mut r = vec![
        1,
        kind,
        0,
        id,
        len[0],
        len[1],
        u8::try_from(pad).unwrap(),
        0,
    ];
    r.extend_from_slice(content);
    r.resize(r.len() + pad, 0);
    r
}

/// The records of a request; `body` in records of 40,000 bytes.
fn request(id: u8, keep: bool, script: &Path, params: &[(&str, &str)], body: &[u8]) -> Vec<u8> {
    let len = body.len().to_string();
    let mut all = vec![
        ("SCRIPT_FILENAME", script.to_str().unwrap()),
        ("SCRIPT_NAME", "/x.php"),
        (
            "REQUEST_METHOD",
            if body.is_empty() { "GET" } else { "POST" },
        ),
        ("CONTENT_LENGTH", if body.is_empty() { "" } else { &len }),
    ];
    all.extend_from_slice(params);
    let mut p = Vec::new();
    for (k, v) in all {
        p.push(u8::try_from(k.len()).unwrap());
        p.extend_from_slice(&(u32::try_from(v.len()).unwrap() | 1 << 31).to_be_bytes());
        p.extend_from_slice(k.as_bytes());
        p.extend_from_slice(v.as_bytes());
    }
    let mut wire = record(BEGIN, id, &[0, 1, u8::from(keep), 0, 0, 0, 0, 0]);
    wire.extend(record(PARAMS, id, &p));
    wire.extend(record(PARAMS, id, b""));
    for part in body.chunks(40_000) {
        wire.extend(record(STDIN, id, part));
    }
    wire.extend(record(STDIN, id, b""));
    wire
}

/// The head and body of the answer to request `id`.
fn answer(s: &mut UnixStream, id: u8) -> (String, String) {
    let mut out = Vec::new();
    loop {
        let mut h = [0u8; 8];
        s.read_exact(&mut h).expect("a record");
        let mut c = vec![0u8; usize::from(u16::from_be_bytes([h[4], h[5]])) + usize::from(h[6])];
        s.read_exact(&mut c).unwrap();
        assert_eq!(h[3], id);
        c.truncate(usize::from(u16::from_be_bytes([h[4], h[5]])));
        match h[1] {
            STDOUT => out.extend(c),
            END => break,
            _ => {}
        }
    }
    let all = String::from_utf8(out).unwrap();
    // (An aborted request ends without any.)
    let (head, body) = all.split_once("\r\n\r\n").unwrap_or(("", &all));
    (head.to_string(), body.to_string())
}

const STATE: &str = r#"<?php
echo getcwd() === __DIR__ ? 'dir' : getcwd(), ' ';
chdir('/'); echo getcwd(), ' ';
echo ini_get('precision'), '>'; ini_set('precision', '5'); echo ini_get('precision'), ' ';
var_export(getenv('STATE_X')); putenv('STATE_X=1'); echo ' ';
echo json_encode([array_key_exists('_SERVER', $GLOBALS), array_key_exists('_ENV', $GLOBALS)]), ' ';
echo include __DIR__ . '/late.php', ' ';
echo json_encode([array_key_exists('_SERVER', $GLOBALS), array_key_exists('_ENV', $GLOBALS)]), ' ';
echo json_encode(apache_request_headers()), ' ', count(get_included_files()), ' ';
require_once __DIR__ . '/x.php';
class A { static $n = 0; } echo ++A::$n;
register_shutdown_function(function () { echo ' ', getcwd() === '/' ? 'root' : getcwd(); });
"#;
const LATE: &str = r"<?php return json_encode([$_SERVER['STATE_X'] ?? null, $_SERVER['HTTP_A_B'] ?? null,
    $_SERVER['PHP_SELF'], $_SERVER['argv'] ?? null, $_SERVER['PHP_AUTH_USER'] ?? null,
    is_int($_SERVER['REQUEST_TIME']), $_SERVER['REQUEST_TIME'] === (int) $_SERVER['REQUEST_TIME_FLOAT'],
    $_ENV['STATE_X'] ?? null, $_ENV['HTTP_A_B'] ?? null]);";

/// The working directory, INI settings, environment and declarations of a
/// request are gone in the next; `$_SERVER` and `$_ENV` are made when code
/// that names them is loaded, and have the environment of that moment.
#[test]
fn a_request_leaves_nothing_behind() {
    let fpm = Fpm::start("state", &["precision=14"]);
    let script = fpm.write("d/x.php", STATE);
    fpm.write("d/late.php", LATE);
    let want = "dir / 14>5 false [false,false] \
        [\"1\",\"q\",\"\\/x.php\",null,\"me\",true,true,\"1\",\"q\"] [true,true] \
        {\"C\":\"2\",\"Authorization\":\"Basic bWU6cHc=\",\"A-B\":\"q\",\"Content-Length\":\"\"} 2 1 root";
    let params = [
        ("HTTP_A_B", "q"),
        ("HTTP_AUTHORIZATION", "Basic bWU6cHc="),
        ("HTTP_C", "2"),
    ];
    for i in 0..5 {
        assert_eq!(fpm.get(&script, &params), want, "request {i}");
    }
}

/// `PHP_VALUE` and `PHP_ADMIN_VALUE` stay for the worker's later requests.
#[test]
fn request_values_stay_for_the_worker() {
    let fpm = Fpm::start("values", &["precision=14"]);
    let script = fpm.write(
        "x.php",
        "<?php echo ini_get('precision'), ' ', var_export(ini_set('precision', '3'), true), ' ', \
         ini_get('precision'), ' ', ini_get('user_agent');",
    );
    assert_eq!(fpm.get(&script, &[]), "14 '14' 3 ");
    let v = [("PHP_VALUE", "precision=7\nuser_agent=u")];
    assert_eq!(fpm.get(&script, &v), "7 '7' 3 u");
    assert_eq!(fpm.get(&script, &[]), "7 '7' 3 u");
    let v = [("PHP_ADMIN_VALUE", "precision=9")];
    for v in [&v[..], &[], &[]] {
        assert_eq!(fpm.get(&script, v), "9 false 9 u");
    }
}

const BODY: &str = "<?php $b = file_get_contents('php://input'); \
    echo $_SERVER['REQUEST_METHOD'], ' ', strlen($b), ' ', md5($b), ' ', json_encode($_GET);";

/// Requests on one kept connection, with and without a body, the records in
/// one piece, byte by byte, and with the end of the body sent late.
#[test]
fn requests_on_a_kept_connection() {
    let fpm = Fpm::start("keep", &[]);
    let script = fpm.write("x.php", BODY);
    let big: Vec<u8> = (0..200_000u32).map(|i| b'a' + (i % 23) as u8).collect();
    let big_want = "POST 200000 d2c19e434c534fa2f60e11227aee2835 {\"a\":\"1\"}";
    let bodies: [(&[u8], &str); 4] = [
        (b"", "GET 0 d41d8cd98f00b204e9800998ecf8427e {\"a\":\"1\"}"),
        (
            b"abc",
            "POST 3 900150983cd24fb0d6963f7d28e17f72 {\"a\":\"1\"}",
        ),
        (&big, ""),
        (b"", "GET 0 d41d8cd98f00b204e9800998ecf8427e {\"a\":\"1\"}"),
    ];
    let params = [("QUERY_STRING", "a=1"), ("CONTENT_TYPE", "text/plain")];
    let mut s = fpm.connect();
    for round in 0..3 {
        for (i, (body, want)) in bodies.iter().enumerate() {
            let wire = request(1, true, &script, &params, body);
            if round == 1 && wire.len() < 10_000 {
                for b in &wire {
                    s.write_all(&[*b]).unwrap();
                }
            } else if round == 2 {
                let (first, last) = wire.split_at(wire.len() - 8);
                s.write_all(first).unwrap();
                std::thread::sleep(Duration::from_millis(30));
                s.write_all(last).unwrap();
            } else {
                s.write_all(&wire).unwrap();
            }
            let got = answer(&mut s, 1).1;
            if body.len() == big.len() {
                assert_eq!(got, big_want, "round {round}, request {i}");
            } else {
                assert_eq!(got, *want, "round {round}, request {i}");
            }
        }
    }
    // (The worker waits for the kept connection's next request until then.)
    drop(s);
    assert_eq!(fpm.get(&script, &params), bodies[0].1);
}

/// A changed script is run as changed, a removed one is not found, and a
/// link to its directory is followed anew for the working directory.
#[test]
fn changed_scripts_and_links() {
    let ini = [
        "opcache.revalidate_freq=0",
        "opcache.file_update_protection=0",
    ];
    let fpm = Fpm::start("changed", &ini);
    let script = fpm.write("a/x.php", "<?php echo 'one ', basename(getcwd());");
    fpm.write("b/x.php", "<?php echo 'other ', basename(getcwd());");
    for _ in 0..3 {
        assert_eq!(fpm.get(&script, &[]), "one a");
    }
    fpm.write("a/x.php", "<?php echo 'second ', basename(getcwd());");
    for _ in 0..3 {
        assert_eq!(fpm.get(&script, &[]), "second a");
    }
    let link = fpm.dir.join("link");
    std::os::unix::fs::symlink(fpm.dir.join("a"), &link).unwrap();
    let linked = link.join("x.php");
    for _ in 0..3 {
        assert_eq!(fpm.get(&linked, &[]), "second a");
    }
    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(fpm.dir.join("b"), &link).unwrap();
    // The realpath cache holds the link's old target (`realpath_cache_ttl`),
    // `chdir()` does not go through it.
    for _ in 0..3 {
        assert_eq!(fpm.get(&linked, &[]), "second b");
    }
    std::fs::remove_file(&script).unwrap();
    // The cached script was opened before it is found gone.
    let gone = fpm.get(&script, &[]);
    assert!(
        gone.starts_with(
            "<br />\n<b>Warning</b>:  Unknown: Failed to open stream: No such file or directory \
             in <b>Unknown</b> on line <b>0</b><br />\n<br />\n<b>Fatal error</b>:  \
             Failed opening required '/"
        ) && gone.ends_with(" in <b>Unknown</b> on line <b>0</b><br />\n"),
        "{gone}"
    );
    for _ in 0..3 {
        assert_eq!(fpm.get(&script, &[]), "No input file specified.\n");
    }
    fpm.write("a/x.php", "<?php echo 'third';");
    assert_eq!(fpm.get(&script, &[]), "third");
}

/// `$_SERVER` and `$_ENV` import the environment once: the one a script names
/// first is what the other starts from, as it was made. Neither has the
/// client's `Proxy:` header as `HTTP_PROXY` (CVE-2016-5385).
#[test]
fn server_and_env_start_from_each_other() {
    // Named in files of their own: each is made when its file is compiled.
    let show = "<?php $seen = []; foreach (['HTTP_PROXY', 'REQUEST_METHOD', 'PHP_SELF', \
                'REQUEST_TIME', 'argc', 'LATE', 'MINE'] as $k) if (isset($a[$k])) $seen[] = $k; \
                echo $name, ': ', implode(' ', $seen), \"\\n\";";
    let scripts = [
        ("server_env", "include 'server'; include 'env';"),
        ("env_server", "include 'env'; include 'server';"),
        (
            "server_changed",
            "putenv('LATE=1'); include 'server'; include 'change'; include 'env';",
        ),
        (
            "env_changed",
            "include 'env'; putenv('LATE=1'); include 'server'; putenv('LATE');",
        ),
    ];
    let both = "S: REQUEST_METHOD PHP_SELF REQUEST_TIME\nE: REQUEST_METHOD PHP_SELF REQUEST_TIME\n";
    let env_first = "E: REQUEST_METHOD\nS: REQUEST_METHOD PHP_SELF REQUEST_TIME\n";
    let with_argc = both.replace("REQUEST_TIME", "REQUEST_TIME argc");
    let swapped = |s: &str| {
        let (server, env) = s.split_once('\n').unwrap();
        format!("{env}{server}\n")
    };
    let runs: [(&str, &[&str], [String; 4]); 5] = [
        (
            "lazy",
            &["variables_order=EGPCS"],
            [
                both.to_string(),
                env_first.to_string(),
                both.replace("REQUEST_TIME", "REQUEST_TIME LATE"),
                env_first.to_string(),
            ],
        ),
        (
            "argc",
            &[
                "variables_order=EGPCS",
                "register_argc_argv=1",
                "error_reporting=0",
            ],
            [
                with_argc.clone(),
                swapped(&with_argc),
                with_argc.clone(),
                swapped(&with_argc),
            ],
        ),
        (
            "eager",
            &["variables_order=EGPCS", "auto_globals_jit=0"],
            [
                both.to_string(),
                swapped(both),
                both.to_string(),
                swapped(both),
            ],
        ),
        (
            "no_env",
            &["variables_order=GPCS"],
            [
                "S: REQUEST_METHOD PHP_SELF REQUEST_TIME\nE: \n".to_string(),
                "E: \nS: REQUEST_METHOD PHP_SELF REQUEST_TIME\n".to_string(),
                "S: REQUEST_METHOD PHP_SELF REQUEST_TIME LATE\nE: \n".to_string(),
                "E: \nS: REQUEST_METHOD PHP_SELF REQUEST_TIME LATE\n".to_string(),
            ],
        ),
        (
            "no_server",
            &["variables_order=EGPC"],
            [
                "S: \nE: REQUEST_METHOD\n".to_string(),
                "E: REQUEST_METHOD\nS: \n".to_string(),
                "S: \nE: REQUEST_METHOD LATE\n".to_string(),
                "E: REQUEST_METHOD\nS: \n".to_string(),
            ],
        ),
    ];
    for (tag, ini, expected) in runs {
        let fpm = Fpm::start(tag, ini);
        for (name, code) in scripts {
            // Files of its own: opcache keeps with a script which of the
            // arrays existed when it was compiled, and makes those again.
            let file = |f: &str, code: &str| fpm.write(&format!("{name}/{f}"), code);
            file("show", show);
            file(
                "server",
                "<?php $a = $_SERVER; $name = 'S'; include 'show';",
            );
            file("env", "<?php $a = $_ENV; $name = 'E'; include 'show';");
            file("change", "<?php $_SERVER['MINE'] = 1;");
            file("x.php", &format!("<?php {code}"));
        }
        for _ in 0..3 {
            for ((name, _), want) in scripts.iter().zip(&expected) {
                let script = fpm.dir.join(name).join("x.php");
                let got = fpm.get(&script, &[("HTTP_PROXY", "http://client/")]);
                assert_eq!(&got, want, "{tag} {name}");
            }
        }
    }
}

/// The realpath cache holds the script, looked up for the request's
/// information, and nothing is looked up again by later requests.
#[test]
fn the_script_is_in_the_realpath_cache() {
    let fpm = Fpm::start("realpath", &[]);
    let script = fpm.write(
        "x.php",
        "<?php echo json_encode(isset(realpath_cache_get()[__FILE__]));",
    );
    for _ in 0..3 {
        assert_eq!(fpm.get(&script, &[]), "true");
    }
}

/// What one large request took is not the worker's for good: of a list of
/// arrays (small blocks and a large one), and of one string (C's worker is
/// at its first size again at once after the string, some ten requests
/// after the list).
#[test]
fn a_large_request_gives_its_memory_back() {
    let fpm = Fpm::start("memory", &[]);
    let script = fpm.write(
        "x.php",
        "<?php $a = []; for ($i = 0; $_GET['q'] === 'list' && $i < 600000; $i++) $a[] = [$i, \"n$i\"]; \
         if ($_GET['q'] === 'string') { $a = str_repeat('x', 150 << 20); $a[5] = 'y'; } \
         echo intdiv((int) explode(' ', file_get_contents('/proc/self/statm'))[1], 256);",
    );
    let resident = |query: &str| -> u32 {
        fpm.get(&script, &[("QUERY_STRING", query)])
            .parse()
            .unwrap()
    };
    for large in ["q=list", "q=string"] {
        let before = (0..3).map(|_| resident("q=")).last().unwrap();
        let big = resident(large);
        assert!(big > before + 100, "{before} MB, then {big} MB");
        let after = (0..12).map(|_| resident("q=")).last().unwrap();
        assert!(
            after < before + 15,
            "{large}: {before}, {big}, then {after} MB"
        );
    }
}

const QUIET: &str = r"<?php
$log = $_SERVER['LOG'];
register_shutdown_function(function () use ($log) {
    file_put_contents($log, connection_status() . ';', FILE_APPEND);
});
for ($i = 0; $i < 400 && !isset($_GET['quick']); $i++) usleep(20000);
echo 'done';";

fn wait_for_log(log: &Path, want: &str) {
    let started = Instant::now();
    loop {
        let text = std::fs::read_to_string(log).unwrap_or_default();
        if text == want {
            return;
        }
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{text:?} is not {want:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// An abort is noticed in every request of the worker, one after others that
/// ended well or were aborted too, on new and kept connections.
#[test]
fn aborts_are_noticed_in_later_requests() {
    if oracle().is_some() {
        return;
    }
    let fpm = Fpm::start("abort", &[]);
    let script = fpm.write("x.php", QUIET);
    let log = fpm.dir.join("abort.log");
    let slow = [("LOG", log.to_str().unwrap())];
    let quick = [("LOG", log.to_str().unwrap()), ("QUERY_STRING", "quick")];
    let mut want = String::new();
    for round in 0..3 {
        assert_eq!(fpm.get(&script, &quick), "done");
        want.push_str("0;");
        // The connection is closed while the script waits.
        let mut s = fpm.connect();
        s.write_all(&request(1, false, &script, &slow, b""))
            .unwrap();
        std::thread::sleep(Duration::from_millis(60));
        drop(s);
        want.push_str("1;");
        wait_for_log(&log, &want);
        if round > 0 {
            continue;
        }
        // FCGI_ABORT_REQUEST, with the request and later; the kept
        // connection goes on.
        let mut kept = fpm.connect();
        for late in [false, true, false] {
            let mut wire = request(1, true, &script, &slow, b"ab");
            let abort = record(ABORT, 1, b"");
            if !late {
                wire.extend(&abort);
            }
            kept.write_all(&wire).unwrap();
            if late {
                std::thread::sleep(Duration::from_millis(60));
                kept.write_all(&abort[..3]).unwrap();
                std::thread::sleep(Duration::from_millis(60));
                kept.write_all(&abort[3..]).unwrap();
            }
            answer(&mut kept, 1);
            // (An abort that came with the request ends the script before its
            // first call: it registered no shutdown function.)
            if late {
                want.push_str("1;");
            }
            wait_for_log(&log, &want);
            kept.write_all(&request(1, true, &script, &quick, b""))
                .unwrap();
            assert_eq!(answer(&mut kept, 1).1, "done");
            want.push_str("0;");
        }
    }
}

/// A child of `pcntl_fork()` that ends without a request shutdown leaves the
/// parent's watch, and the worker's next requests, alone.
#[test]
fn a_forked_child_leaves_the_worker_alone() {
    if oracle().is_some() {
        return;
    }
    let fpm = Fpm::start("fork", &[]);
    let fork = fpm.write(
        "fork.php",
        "<?php $p = pcntl_fork(); if ($p === 0) { usleep(20000); posix_kill(posix_getpid(), 9); } \
         pcntl_waitpid($p, $st); echo pcntl_wtermsig($st);",
    );
    let script = fpm.write("x.php", QUIET);
    let log = fpm.dir.join("fork.log");
    let slow = [("LOG", log.to_str().unwrap())];
    let mut want = String::new();
    for _ in 0..3 {
        assert_eq!(fpm.get(&fork, &[]), "9");
        let mut s = fpm.connect();
        s.write_all(&request(1, false, &script, &slow, b""))
            .unwrap();
        std::thread::sleep(Duration::from_millis(60));
        drop(s);
        want.push_str("1;");
        wait_for_log(&log, &want);
    }
}

/// `fastcgi_finish_request()` ends the answer, the script goes on, and the
/// next requests are served.
#[test]
fn a_finished_request_goes_on() {
    let fpm = Fpm::start("finish", &[]);
    let script = fpm.write(
        "x.php",
        "<?php echo 'a'; var_dump(fastcgi_finish_request()); echo 'b'; usleep(30000); \
         file_put_contents($_SERVER['LOG'], connection_status() . ';', FILE_APPEND);",
    );
    let log = fpm.dir.join("finish.log");
    let params = [("LOG", log.to_str().unwrap())];
    for i in 1..4 {
        assert_eq!(fpm.get(&script, &params), "a");
        wait_for_log(&log, &"0;".repeat(i));
    }
}

/// SIGQUIT ends a worker that waits for its next request, and a new one
/// takes its place; the master's own SIGQUIT ends all.
#[test]
fn a_waiting_worker_is_told_to_quit() {
    let mut fpm = Fpm::start("quit", &[]);
    let script = fpm.write("x.php", "<?php echo getmypid();");
    for _ in 0..3 {
        let pid = fpm.get(&script, &[]);
        assert_eq!(pid, fpm.get(&script, &[]));
        assert_eq!(pid, fpm.worker().to_string());
        std::thread::sleep(Duration::from_millis(50));
        Command::new("kill").args(["-QUIT", &pid]).status().unwrap();
        let started = Instant::now();
        while matches!(fpm.worker().to_string(), p if p == pid || p == "0") {
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "the worker stays"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    fpm.get(&script, &[]);
    let master = fpm.child.id().to_string();
    Command::new("kill")
        .args(["-QUIT", &master])
        .status()
        .unwrap();
    let started = Instant::now();
    while fpm.child.try_wait().unwrap().is_none() {
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the master stays"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The superglobals a request has nothing for are arrays of their own
/// (`array_init()`), not the one immutable empty array: a script sees it in
/// their refcount and in the possible roots of the collector.
#[test]
fn empty_superglobals_are_arrays_of_their_own() {
    let fpm = Fpm::start("superglobals", &[]);
    let script = fpm.write(
        "main.php",
        "<?php $_REQUEST; foreach (['_GET', '_POST', '_COOKIE', '_FILES', '_REQUEST'] as $n) {
            ob_start(); debug_zval_dump($GLOBALS[$n]); $s = ob_get_clean();
            echo $n, str_contains($s, 'interned') ? ' shared ' : ' own ', count($GLOBALS[$n]), ', '; }",
    );
    let empty = "_GET own 0, _POST own 0, _COOKIE own 0, _FILES own 0, _REQUEST own 0, ";
    for _ in 0..2 {
        assert_eq!(fpm.get(&script, &[]), empty);
    }
    let get = [("QUERY_STRING", "a=1")];
    let filled = "_GET own 1, _POST own 0, _COOKIE own 0, _FILES own 0, _REQUEST own 1, ";
    assert_eq!(fpm.get(&script, &get), filled);
}

const LATE_INI: [&str; 3] = [
    "opcache.revalidate_freq=0",
    "opcache.file_update_protection=0",
    "opcache.validate_timestamps=1",
];

/// The scripts of [`functions_first_needed_late`].
const LATE_LIB: &str = r#"<?php
/** one */
function one(int $a, string ...$rest) { static $n = 5; $n++; return "one:$a:" . count($rest) . ":$n"; }
function two(array &$x, ?T $t = null): ?string { $x[] = __FUNCTION__; return implode(",", $x); }
function gen($n) { for ($i = 0; $i < $n; $i++) { $got = yield $i => "g$i"; if ($got) echo "[$got]"; } return "end"; }
function outer() { function inner($v) { return "inner:$v"; } $k = 3; return [fn($x) => $x * $k, function () { static $c = 0; return ++$c; }]; }
trait T {
    protected static int $made = 0;
    /** in trait */
    public function hello(string $who = PHP_VERSION_ID > 1 ? "you" : "me") { static $calls = 0; $calls++; self::$made++; return static::class . "/" . self::class . "/" . __TRAIT__ . ":$who:$calls:" . self::$made; }
    abstract function need(): string;
}
abstract class Base { use T; const K = [1, 'a' => self::class]; public function __construct(protected int $v = 7) {}
    public function shared() { return $this->need() . $this->v . json_encode(static::K); } public static function make(...$a) { return new static(...$a); } }
class Child extends Base { use T { hello as protected hi; } public string $hooked { get => "h" . $this->v; set { $this->v = (int)$value; } }
    function need(): string { return "child"; } function hello(string $who = "c") { return "over " . $this->hi($who); } }
final class Other extends Base { function need(): string { return "other"; } function fails() { throw new LogicException("x"); } }
return "lib";
"#;

const LATE_MAIN: &str = r#"<?php
echo include_once __DIR__ . "/lib.php", "|";
foreach (explode(",", $_GET['q'] ?? $_SERVER['QUERY_STRING']) as $what) switch ($what) {
case 'none': break;
case 'reflect':
    $f = new ReflectionFunction('one');
    echo $f->getDocComment(), $f->getNumberOfParameters(), $f->getNumberOfRequiredParameters(), json_encode($f->getStaticVariables()), $f->getStartLine(), "-", $f->getEndLine(), ";";
    echo (new ReflectionFunction('gen'))->isGenerator() ? "gen" : "", new ReflectionParameter('two', 1), ";";
    $m = new ReflectionMethod('Child', 'hi'); echo $m->getDocComment(), $m->class, json_encode($m->getStaticVariables()), $m->getParameters()[0]->getDefaultValue(), ";";
    echo count((new ReflectionClass('Other'))->getMethods()), (new ReflectionProperty('Child', 'hooked'))->getHook(PropertyHookType::Get)->name; break;
case 'one': echo one(1), one(2, "a", "b"); break;
case 'two': $x = ["p"]; echo two($x), count($x); break;
case 'gen': $g = gen(2); foreach ($g as $k => $v) echo $k, $v; echo $g->getReturn(); $g = gen(3); $g->current(); echo $g->send("s"); break;
case 'outer': [$a, $b] = outer(); echo $a(5), $b(), $b(), inner(1); break;
case 'child': $c = new Child(1); echo $c->hello(), ";", $c->hello("w"), ";", $c->hooked; $c->hooked = "44"; echo $c->hooked; break;
case 'base': echo Child::make(2)->shared(), Other::make()->shared(), (new Other)->hello("o"); break;
case 'callable': $f = strrev(...); $g = one(...); echo $f("ab"), $g(9), Closure::fromCallable([new Other(3), 'shared'])(), implode(",", array_map('one', [1])); break;
case 'throw': try { (new Other)->fails(); } catch (LogicException $e) { echo $e->getLine(), basename($e->getFile()), $e->getTraceAsString() === "" ? "" : count($e->getTrace()); } break;
case 'reset': var_dump(opcache_reset()); break;
case 'invalidate': var_dump(opcache_invalidate(__DIR__ . "/lib.php", true)); break;
case 'change': file_put_contents(__DIR__ . "/lib.php", str_replace("one:", "ONE:", file_get_contents(__DIR__ . "/lib.php"))); touch(__DIR__ . "/lib.php", 1700001000); clearstatcache(); break;
case 'fork': $p = pcntl_fork(); if (!$p) { usleep(300000); echo one(3); file_put_contents(__DIR__ . "/forked", one(4) . (new Child(8))->hello()); posix_kill(getmypid(), 9); } break;
case 'forked': for ($i = 0; $i < 100 && !is_file(__DIR__ . "/forked"); $i++) usleep(50000); echo file_get_contents(__DIR__ . "/forked"); break;
}
echo ".";
"#;

/// A worker that finds a script in the segment another one filled reads each
/// function when it is first needed: here after a reflection, an override, a
/// reset, an invalidation or a changed file came between, in one request or
/// over several.
#[test]
fn functions_first_needed_late() {
    let fpm = Fpm::start("late", &LATE_INI);
    let lib = fpm.write("lib.php", LATE_LIB);
    let main = fpm.write("main.php", LATE_MAIN);
    let ask = |q: &str| fpm.get(&main, &[("QUERY_STRING", q)]);
    let next_worker = || fpm.next_worker();
    let mut got = String::new();
    let mut run = |what: &[&str]| {
        for q in what {
            got += &format!("{q}: {}\n", ask(q));
        }
    };
    run(&["none"]);
    next_worker();
    run(&[
        "none",
        "reflect",
        "reflect,one",
        "one,reflect",
        "two",
        "gen",
        "outer",
        "child",
        "base",
    ]);
    next_worker();
    run(&["child,base,child", "callable", "throw", "outer,gen,two"]);
    next_worker();
    // The restart comes with the next request; what this one needs after
    // asking for it is still what it included.
    run(&["reset,one,child", "none", "base,outer"]);
    next_worker();
    run(&["none", "reset", "one,gen", "callable"]);
    next_worker();
    run(&[
        "invalidate,one,child",
        "base",
        "invalidate",
        "reflect,throw",
    ]);
    next_worker();
    run(&["change,one,child", "one"]);
    next_worker();
    run(&["one,base"]);
    drop(lib);
    let want = include_str!("fpm_late_functions.out");
    if std::env::var_os("PHP_FPM_WRITE").is_some() {
        std::fs::write("tests/fpm_late_functions.out", &got).unwrap();
        return;
    }
    assert_eq!(got, want);
}

/// The same from the worker that compiled the script: it runs the op arrays
/// it compiled in that request, and reads the ones it did not use then from
/// the segment later.
#[test]
fn the_worker_that_compiled_a_script_needs_functions_late() {
    let queries = [
        "none",
        "none",
        "reflect",
        "reflect,one",
        "one,reflect",
        "two",
        "gen",
        "outer",
        "child",
        "base",
    ];
    // (What the first worker that found the script answers there.)
    let want: Vec<&str> = include_str!("fpm_late_functions.out")
        .split_inclusive(".\n")
        .take(queries.len())
        .collect();
    // Every request once the one that compiles.
    for first in 0..queries.len() {
        let fpm = Fpm::start("latecompiler", &LATE_INI);
        fpm.write("lib.php", LATE_LIB);
        let main = fpm.write("main.php", LATE_MAIN);
        for i in [first].into_iter().chain(0..queries.len()) {
            let got = fpm.get(&main, &[("QUERY_STRING", queries[i])]);
            assert_eq!(format!("{}: {got}\n", queries[i]), want[i], "after {first}");
        }
    }
}

/// A child of `pcntl_fork()` that outlives its parent's request, and the
/// restart of the cache after it, calls functions nothing had called before.
/// (Not against the oracle: Ubuntu's php-fpm has no pcntl.)
#[test]
fn a_forked_child_needs_functions_after_a_restart() {
    if oracle().is_some() {
        return;
    }
    let fpm = Fpm::start("latefork", &LATE_INI);
    fpm.write("lib.php", LATE_LIB);
    let main = fpm.write("main.php", LATE_MAIN);
    let ask = |q: &str| fpm.get(&main, &[("QUERY_STRING", q)]);
    assert_eq!(ask("none"), "lib|.");
    fpm.next_worker();
    assert_eq!(ask("fork"), "lib|.");
    assert_eq!(ask("reset"), "lib|bool(true)\n.");
    // The restart, and other scripts in the place of these.
    fpm.write("lib.php", &LATE_LIB.replace("one", "eno"));
    assert_eq!(ask("none"), "lib|.");
    assert_eq!(ask("forked"), "lib|one:4:0:7over Child/Child/T:c:1:1.");
}

/// A session's save handler, run by the module's request shutdown, is code of
/// the request like any other: the cache is still on, and a function of it
/// that nothing had called is there.
#[test]
fn a_save_handler_runs_before_the_cache_is_left() {
    let fpm = Fpm::start("latesave", &LATE_INI);
    fpm.write(
        "handler.php",
        r#"<?php class H implements SessionHandlerInterface, SessionIdInterface, SessionUpdateTimestampHandlerInterface {
        function open($p, $n): bool { return true; } function close(): bool { return note("close"); }
        function read($id): string { return ""; } function gc($t): int { return 0; }
        function write($id, $d): bool { return note("write:$d:" . json_encode(opcache_get_status(false)["opcache_enabled"] ?? null)); }
        function destroy($id): bool { return true; } function create_sid(): string { return "abc"; }
        function validateId($id): bool { return true; } function updateTimestamp($id, $d): bool { return true; } }
        function note($s) { return (bool)file_put_contents(__DIR__ . "/notes", "$s;", FILE_APPEND); }"#,
    );
    let main = fpm.write(
        "main.php",
        r#"<?php if ($_SERVER["QUERY_STRING"] === "notes") { echo file_get_contents(__DIR__ . "/notes"); return; }
        require __DIR__ . "/handler.php"; ini_set("session.use_cookies", 0); session_id("abc");
        session_set_save_handler(new H, false); session_start(); $_SESSION["a"] = 1; echo "ok";"#,
    );
    let ask = |q: &str| fpm.get(&main, &[("QUERY_STRING", q)]);
    assert_eq!(ask("save"), "ok");
    fpm.next_worker();
    assert_eq!(ask("save"), "ok");
    let once = "write:a|i:1;:true;close;";
    assert_eq!(ask("notes"), format!("{once}{once}"));
}

/// The `header_register_callback()` of a request without output runs at its
/// very end, and is code of the request all the same: its constants are
/// there, the cache is still on, and so is a function nothing had called.
#[test]
fn a_header_callback_runs_before_the_cache_is_left() {
    let fpm = Fpm::start("latehead", &LATE_INI);
    let main = fpm.write(
        "main.php",
        r#"<?php define("A_CONSTANT", "its value"); const ANOTHER = [A_CONSTANT, 2];
        function called_last() { return json_encode([A_CONSTANT, ANOTHER, opcache_get_status(false)["opcache_enabled"] ?? null]); }
        header_register_callback(function () { header("X-Last: " . called_last()); });"#,
    );
    let ask = || {
        let mut s = fpm.connect();
        s.write_all(&request(1, false, &main, &[], b"")).unwrap();
        let (head, body) = answer(&mut s, 1);
        let last = head.lines().find(|l| l.starts_with("X-Last"));
        format!("{} {body}", last.unwrap_or(&head))
    };
    let want = r#"X-Last: ["its value",["its value",2],true] "#;
    assert_eq!(ask(), want);
    fpm.next_worker();
    assert_eq!(ask(), want);
    assert_eq!(ask(), want);
}

/// While one worker clears up after a request, another restarts the cache
/// and puts other strings where the request's names were: its constants are
/// gone all the same, for the next request to define them again. (The
/// objects make the clearing up take long enough.)
#[test]
fn constants_leave_with_their_request_when_another_worker_restarts_the_cache() {
    let fpm = Fpm::with_workers(2, "restart", &LATE_INI);
    let define = |prefix: &str| -> String {
        (0..40)
            .map(|i| format!("define('{prefix}_CONSTANT_{i:02}', $v); "))
            .collect()
    };
    let page = fpm.write(
        "page.php",
        &format!(
            "<?php $v = $_SERVER['QUERY_STRING']; {} class Held {{ public $list = [1]; }}
            for ($i = 0; $i < 60000; $i++) {{ $held[$i] = new Held; $held[$i]->list[] = $i; }}
            echo ONE_CONSTANT_00, ONE_CONSTANT_39;",
            define("ONE")
        ),
    );
    let other = fpm.write(
        "other.php",
        &format!("<?php $v = 7; {} echo TWO_CONSTANT_39;", define("TWO")),
    );
    let reset = fpm.write("reset.php", "<?php echo json_encode(opcache_reset());");
    for round in 0..6 {
        let ask = |q: &str| fpm.get(&page, &[("QUERY_STRING", q)]);
        for q in ["a", "b", "c", "d"] {
            assert_eq!(ask(q), format!("{q}{q}"), "round {round}");
        }
        // (The answer is there before its worker has cleared up.)
        assert_eq!(fpm.get(&reset, &[]), "true", "round {round}");
        assert_eq!(fpm.get(&other, &[]), "7", "round {round}");
    }
}

/// The answers of `scripts` (folder, file and query) from the worker that
/// compiled them and from one that found them in the segment.
fn from_two_workers(tag: &str, fixture: &str, queries: &[&str]) -> [Vec<String>; 2] {
    let ini = ["html_errors=0", "display_errors=1", "error_reporting=-1"];
    let fpm = Fpm::start(tag, &[&LATE_INI[..], &ini].concat());
    let src = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join(fixture);
    for entry in std::fs::read_dir(&src).unwrap().flatten() {
        let text = std::fs::read_to_string(entry.path()).unwrap();
        fpm.write(entry.file_name().to_str().unwrap(), &text);
    }
    let main = fpm.dir.join("main.php");
    [(); 2].map(|()| {
        let ask = |q: &&str| fpm.get(&main, &[("QUERY_STRING", q)]);
        let answers = queries.iter().map(ask).collect();
        fpm.next_worker();
        answers
    })
}

/// A file with a jump table in its main code (`match`), whose array's layout
/// is not what its keys would make: read from the segment by the worker that
/// stored it and by the next.
#[test]
fn a_jump_table_read_by_another_worker() {
    let [first, second] = from_two_workers("sites", "kept_sites", &["v=1&n=1", "v=2&n=2"]);
    assert!(first.iter().all(|a| a.contains("\nmany: ")), "{first:?}");
    assert_eq!(first, second);
}

/// Constant arrays of all layouts and jump tables, in functions first called
/// by another worker than the one that compiled them.
#[test]
fn constant_arrays_read_by_another_worker() {
    let [first, second] = from_two_workers("arrays", "late_arrays", &["none", "all"]);
    let out = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/late_arrays/expected.out");
    if std::env::var_os("PHP_FPM_WRITE").is_some() {
        std::fs::write(out, &first[1]).unwrap();
        return;
    }
    let want = std::fs::read_to_string(out).unwrap();
    assert_eq!((first[0].as_str(), first[1].as_str()), ("none", &*want));
    assert_eq!(first, second);
}

/// A preloaded script of everything a script can declare, all of it first used
/// after the restart of the cache, when other strings are where the segment
/// had those of the scripts before; by the worker that restarted it and by the
/// next. The expected text is C's answer.
#[test]
fn preloaded_code_first_used_after_a_restart() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/preload_restart");
    let preload = format!("opcache.preload={}", src.join("preload.php").display());
    let ini = ["html_errors=0", "display_errors=1", "error_reporting=-1"];
    let fpm = Fpm::start("latepre", &[&LATE_INI[..], &ini, &[&preload]].concat());
    let copy = |name: &str| fpm.write(name, &std::fs::read_to_string(src.join(name)).unwrap());
    copy("lib.php");
    let main = copy("main.php");
    let ask = |q: &str| {
        let answer = fpm.get(&main, &[("QUERY_STRING", q)]);
        answer.replace(&*src.to_string_lossy(), "")
    };
    let mut answers = Vec::new();
    for _ in 0..2 {
        assert_eq!(
            [ask("none"), ask("reset"), ask("none")],
            ["none", "true", "none"]
        );
        answers.extend([ask("all"), ask("all"), ask("reset"), ask("all")]);
        fpm.next_worker();
        answers.push(ask("all"));
    }
    let out = src.join("expected.out");
    if std::env::var_os("PHP_FPM_WRITE").is_some() {
        std::fs::write(&out, &answers[0]).unwrap();
    }
    let want = std::fs::read_to_string(out).unwrap();
    for (i, got) in answers.iter().enumerate() {
        assert_eq!(
            got,
            if [2, 7].contains(&i) { "true" } else { &want },
            "answer {i}"
        );
    }
}

/// The preload script's request ends before the first one begins: the objects
/// it left in static properties and variables, constants, handlers, cycles, a
/// generator and a fiber are gone, and every worker numbers its own from 1.
/// The expected line is C's answer.
#[test]
fn objects_of_the_preload_script_are_gone() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/preload_objects");
    let preload = format!("opcache.preload={}", src.join("preload.php").display());
    let fpm = Fpm::start("preobj", &[&LATE_INI[..], &[&preload]].concat());
    let main = std::fs::read_to_string(src.join("main.php")).unwrap();
    let main = fpm.write("main.php", &main);
    for worker in 0..2 {
        for n in 0..3 {
            assert_eq!(
                fpm.get(&main, &[]),
                "[1,3,2,4,null,[],null,null,1,false,0,0,0]",
                "answer {n} of worker {worker}"
            );
        }
        fpm.next_worker();
    }
}

/// After a restart of the cache the strings of a script lie where another
/// script's were: names of the same lengths, in the same order. What a worker
/// knew of a name by its address is not said of the other one, nor in a
/// request that runs without the cache.
#[test]
fn names_at_the_address_of_another_after_a_restart() {
    let fpm = Fpm::start("names", &LATE_INI);
    let script = |function: &str, method: &str, class: &str| {
        format!(
            r#"<?php $list = [3, 1, 2]; $e = new ErrorException("message", 1, 2, "file of it", 77, new Error("previous"));
            class Known{class} {{ public $some{class} = "{class}"; function call{class}() {{ return "{method}"; }} }}
            $o = new Known{class}; $o->some{class} .= "!";
            echo json_encode([{function}($list), $e->{method}(), class_exists("Unknown{class}"), $o->some{class}, $o->call{class}()]);"#
        )
    };
    let scripts = [
        (
            script("array_reverse", "getMessage", "Alpha"),
            r#"[[2,1,3],"message",false,"Alpha!","getMessage"]"#,
        ),
        (
            script("array_product", "getPrevious", "Gamma"),
            r#"[6,{},false,"Gamma!","getPrevious"]"#,
        ),
        (
            script("array_unshift", "getSeverity", "Delta"),
            r#"[3,2,false,"Delta!","getSeverity"]"#,
        ),
    ];
    let reset = fpm.write("reset.php", "<?php echo json_encode(opcache_reset());");
    for (i, (text, want)) in scripts.iter().cycle().take(6).enumerate() {
        let main = fpm.write("main.php", text);
        for _ in 0..3 {
            assert_eq!(fpm.get(&main, &[]), *want, "script {i}");
        }
        assert_eq!(fpm.get(&reset, &[]), "true");
    }
    // (A worker given this value keeps it.)
    let off = [("PHP_VALUE", "opcache.enable=0")];
    for (i, (text, want)) in scripts.iter().enumerate() {
        let main = fpm.write("main.php", text);
        assert_eq!(fpm.get(&main, &off), *want, "script {i} without the cache");
    }
}

/// A file of `count` classes with names, constants and keys of its own for each
/// `round`, whose methods are called by a name in a variable. It says the
/// worker's process, and `-` for each wrong answer.
fn many_names(n: usize, round: usize, count: usize) -> String {
    let classes: Vec<String> = (0..count)
        .map(|k| {
            let name = format!("{}{n}x{round}x{k}", "Nm".repeat(1 + (n + round + k) % 7));
            format!(
                "class {name} {{ const {name}_KEY = 'of {name}'; public $p{name} = ['{name}_key' => '{name}_text', 'n' => {k}];
                function get{name}() {{ return $this->p{name}['{name}_key'] . self::{name}_KEY; }} }}
                $m = 'GET{name}'; if ((new {name})->$m() !== '{name}_textof {name}') echo '-';"
            )
        })
        .collect();
    format!("<?php\n{}\necho getmypid(), ' ';", classes.join("\n"))
}

/// What a worker keeps of scripts has their names in the segment, where a
/// restart writes others. It is given up then without a look at them: here by
/// a worker that had nothing to do from before files were changed until after
/// the restart, when another one had filled the segment again. (A build with
/// debug assertions ends a worker that takes one string for another.)
#[test]
fn names_of_scripts_are_not_read_after_a_restart() {
    let fpm = Fpm::with_workers(2, "oldnames", &LATE_INI);
    let write =
        |n: usize, round: usize| fpm.write(&format!("lib{n}.php"), &many_names(n, round, 12));
    let reset = fpm.write("reset.php", "<?php opcache_reset(); echo getmypid(), ' ';");
    // (Closed when it is answered: the worker waits for that.)
    let goes_on_with = |mut waits: UnixStream, script: &Path| {
        waits
            .write_all(&request(1, false, script, &[], b""))
            .unwrap();
        answer(&mut waits, 1).1
    };
    for round in 0..4 {
        let libs: Vec<PathBuf> = (0..4).map(|n| write(n, round)).collect();
        // A connection without a request keeps one worker, before its request
        // has begun: the other one answers.
        let waits = fpm.connect();
        let one = fpm.get(&libs[0], &[]);
        for lib in &libs {
            assert_eq!(fpm.get(lib, &[]), one);
        }
        let other = goes_on_with(waits, &libs[0]);
        assert!(other != one && other.len() > 1, "{one:?}, {other:?}");
        // Now the one that has seen every file goes on, or the other: both do
        // in turn, as the system wakes them.
        let waits = fpm.connect();
        let goes_on = fpm.get(&libs[1], &[]);
        for lib in &libs {
            assert_eq!(fpm.get(lib, &[]), goes_on);
        }
        for n in 0..2 {
            write(n, round + 1000);
            assert_eq!(fpm.get(&libs[n], &[]), goes_on);
        }
        assert_eq!(fpm.get(&reset, &[]), goes_on);
        for n in [3, 1, 0, 2] {
            assert_eq!(fpm.get(&libs[n], &[]), goes_on);
        }
        let waited = if goes_on == one { &other } else { &one };
        assert_eq!(goes_on_with(waits, &libs[1]), *waited, "round {round}");
    }
}

/// Files written again with other names, a restart of the cache each time, and
/// files a request includes first after another worker asked for the restart:
/// nothing of a script is left in a worker then, neither of the ones that are
/// gone from the disk nor of those given up. (A build with debug assertions
/// looks, and ends the worker over a block.)
#[test]
fn scripts_with_new_names_leave_nothing_after_a_restart() {
    let fpm = Fpm::with_workers(2, "newnames", &LATE_INI);
    let reset = fpm.write("reset.php", "<?php opcache_reset(); echo getmypid(), ' ';");
    let late = fpm.write(
        "late.php",
        "<?php touch(__DIR__ . '/begun');
        for ($i = 0; $i < 4000 && !file_exists(__DIR__ . '/go'); $i++) { usleep(5000); clearstatcache(); }
        for ($n = $_SERVER['QUERY_STRING']; $n < 8; $n += 2) include __DIR__ . \"/lib$n.php\";",
    );
    let mut workers = std::collections::BTreeSet::new();
    for round in 0..24 {
        for n in 0..8 {
            // (One file stays as it is, each time another.)
            if round == 0 || n != round % 8 {
                fpm.write(&format!("lib{n}.php"), &many_names(n, round, 60));
            }
        }
        for n in 0..3 {
            let lib = fpm.dir.join(format!("lib{}.php", (round + n * 3) % 8));
            workers.insert(fpm.get(&lib, &[]));
        }
        let mut s = fpm.connect();
        let first = [("QUERY_STRING", if round % 2 == 0 { "0" } else { "1" })];
        s.write_all(&request(1, false, &late, &first, b"")).unwrap();
        fpm.wait_for("begun");
        workers.insert(fpm.get(&reset, &[]));
        std::fs::write(fpm.dir.join("go"), "").unwrap();
        let got = answer(&mut s, 1).1;
        let pid = got.split_inclusive(' ').next().unwrap_or("none");
        assert_eq!(got, pid.repeat(4), "round {round}");
        workers.insert(pid.to_owned());
        std::fs::remove_file(fpm.dir.join("go")).unwrap();
        std::fs::remove_file(fpm.dir.join("begun")).unwrap();
        assert_eq!(
            workers.len(),
            2,
            "round {round}, a worker ended: {workers:?}"
        );
    }
}

/// The streams of [`the_streams_left_open_are_closed_in_every_request`].
const LEFT_OPEN: &str = r#"<?php
class W {
    public $context;
    public $name;
    function stream_open($path, $mode, $options, &$opened) { $this->name = substr($path, -1); return true; }
    function stream_write($data) { return strlen($data); }
    function stream_flush() { note("flush$this->name"); return true; }
    function stream_close() { note("close$this->name"); echo 'too late'; }
}
function note($what) { file_put_contents(__DIR__ . '/notes', $what . ' ', FILE_APPEND); }
stream_wrapper_register('late', 'W');
$open = [];
foreach ([1, 2, 3, 4, 5] as $i) fwrite($open[] = fopen("late://$i", 'w'), 'x');
echo $_SERVER['QUERY_STRING'];
"#;

/// Under php-fpm the first numbers are a script's own streams', the CLI's
/// `STDIN`, `STDOUT` and `STDERR` have them there: from the second request
/// on, when nothing is opened to compile the script. Each is flushed and
/// closed with its request, its object goes (a debug build ends the worker
/// otherwise), and what is written then isn't part of the answer.
#[test]
fn the_streams_left_open_are_closed_in_every_request() {
    let fpm = Fpm::start("leftopen", &LATE_INI);
    let main = fpm.write("main.php", LEFT_OPEN);
    let mut worker = None;
    for q in ["a", "b", "c"] {
        assert_eq!(fpm.get(&main, &[("QUERY_STRING", q)]), q);
        let now = fpm.worker();
        assert_eq!(*worker.get_or_insert(now), now);
        let log = std::fs::read_to_string(fpm.dir.join("notes")).unwrap_or_default();
        assert!(
            log.ends_with("flush5 close5 flush4 close4 flush3 close3 flush2 close2 flush1 close1 "),
            "{q}: {log}"
        );
        std::fs::write(fpm.dir.join("notes"), "").unwrap();
    }
}

/// A fatal error in the header callback, before any header is out, makes
/// the answer a 500 without the output that sent them; what a shutdown
/// function adds then is part of it.
#[test]
fn a_fatal_error_of_the_header_callback_answers_500() {
    let fpm = Fpm::start("headfatal", &LATE_INI);
    let main = fpm.write(
        "main.php",
        r#"<?php ini_set('display_errors', '0');
        header_register_callback(function () { trigger_error('fatal', E_USER_ERROR); });
        if ($_SERVER['QUERY_STRING'] === 'late') register_shutdown_function(function () { header('X-Late: 1'); echo 'late'; });
        if ($_SERVER['QUERY_STRING'] === 'buffer') ob_start();
        echo 'body';"#,
    );
    for (q, header, body) in [
        ("", false, ""),
        ("late", true, "late"),
        ("buffer", false, ""),
    ] {
        let mut s = fpm.connect();
        s.write_all(&request(1, false, &main, &[("QUERY_STRING", q)], b""))
            .unwrap();
        let (head, got) = answer(&mut s, 1);
        assert!(head.contains("Status: 500 "), "{q}: {head}");
        assert_eq!(head.contains("X-Late: 1"), header, "{q}: {head}");
        assert_eq!(head.matches("Content-type").count(), 1, "{q}: {head}");
        assert_eq!(got, body, "{q}");
    }
}

/// What a worker keeps of its scripts is given up at a restart of the cache,
/// and what it kept of a file when enough of it was written again: classes,
/// functions, their literal arrays, whatever shares these and the caches
/// that know them by address. (A build with debug assertions ends the worker
/// when something still has a literal array, or anything else is left.)
#[test]
fn restarts_and_rewrites_give_up_what_was_kept() {
    let fpm = Fpm::start(
        "giveup",
        &[
            "opcache.validate_timestamps=1",
            "opcache.revalidate_freq=0",
            "opcache.file_update_protection=0",
        ],
    );
    let base = r#"<?php
namespace Kept;
interface Named { const PARTS = ['a' => [1, 2, ['deep' => 'a text of some length']], 'b' => 'x']; }
abstract class Base implements Named {
    const ALL = self::PARTS + ['c' => [4, 5]];
    protected array $list = [10, 20, ['thirty' => 30]];
    public static array $shared = ['s' => [1, 2, 3]];
    public function __construct(protected array $given = ['g' => [7, 8]]) {}
    public function list(array $more = self::ALL): array { return [$this->list, $this->given, $more]; }
}
"#;
    let code = r#"<?php
use Kept\Base;
require_once __DIR__ . '/base.php';
enum Suit: string { case A = 'a'; case B = 'b'; const MAP = ['one' => [1], 'two' => [2, 2]]; }
#[Attribute] class Note { public function __construct(public array $of = ['n' => [9]]) {} }
#[Note(['given' => [1, 2]])] final class Child extends Base {
    const OWN = [Base::PARTS['a'], Suit::MAP];
    public array $own = self::OWN;
    public ?DateTimeImmutable $at = null;
}
function tables(string $k): array {
    static $seen = ['first' => [0, 0]];
    $seen[$k] = [count($seen)];
    return [$seen, ['x' => [1, 2, 3], 'y' => ['z' => 'another text here']][$k] ?? null];
}
$c = new Child;
$c->at = new DateTimeImmutable('2020-02-03 04:05:06 UTC');
Base::$shared['s'][] = count(Base::$shared['s']);
preg_match('/(\d+)-(\d+)/', $c->at->format('Y-m'), $m);
$note = (new ReflectionClass($c))->getAttributes()[0]->newInstance();
$sorted = array_map(fn (array $p): int => count($p), [Child::ALL['a'], [1], []]);
echo md5(serialize([$c->list(), $c->own, Base::$shared, tables('x'), tables('q'), $m, $note, $sorted,
    Suit::from('b')->name, clone $c, mb_encoding_aliases('UTF-8'), match (true) { default => [1, [2]] }])),
    ' ', count(include __DIR__ . '/data.php'), "\n";
if (isset($_GET['reset'])) { opcache_reset(); }
"#;
    fpm.write("base.php", base);
    let page = fpm.write("page.php", code);
    let data = |n: usize| {
        // (Some 3 MB of arrays: every second one makes the worker start again.)
        let rows: Vec<String> = (0..n)
            .map(|i| format!("'k{i}' => [{i}, 'v{i}', ['t' => {i}.5]],"))
            .collect();
        format!("<?php return [{}];", rows.join("\n"))
    };
    fpm.write("data.php", &data(3000));
    let first = fpm.get(&page, &[]);
    let (sum, count) = first.trim().split_once(' ').expect("two words");
    assert_eq!((sum.len(), count), (32, "3000"), "{first}");
    for round in 0..8 {
        // Restarts, also one right after the other.
        for query in ["reset=1", "reset=1", "", ""] {
            assert_eq!(
                fpm.get(&page, &[("QUERY_STRING", query)]),
                first,
                "round {round}"
            );
        }
    }
    for n in 0..8 {
        fpm.write("data.php", &data(8000 + n));
        if n % 3 != 2 {
            // (A script that stays when the others go: its class has arrays
            // of theirs, by inheritance and by constant expressions.)
            fpm.write("page.php", code);
        }
        let want = format!("{sum} {}\n", 8000 + n);
        for _ in 0..3 {
            assert_eq!(fpm.get(&page, &[]), want);
        }
        if n % 3 == 0 {
            fpm.write("base.php", base);
            assert_eq!(fpm.get(&page, &[]), want);
        }
    }
}

/// The worker that first reads a function from the segment makes its constant
/// arrays, one in another, and frees them once they lie in the segment for all.
/// They are gone from the list of those a restart frees then. (A build with
/// debug assertions overwrites what is freed here: a worker that frees one
/// twice, or uses one after that, ends.)
#[test]
fn arrays_put_into_the_segment_are_freed_once() {
    let poison = [("BUZZS_POISON_FREED", "1")];
    let fpm = Fpm::with_env(2, "freeonce", &LATE_INI, &poison);
    let functions: Vec<String> = (0..24)
        .map(|i| {
            format!(
                "function f{i}() {{ return ['a' => [{i}, ['deep' => ['text {i}', [1.5, {i}]]]], 'b' => [[{i}]]]; }}"
            )
        })
        .collect();
    let main = fpm.write(
        "main.php",
        &format!(
            "<?php {} $f = $_SERVER['QUERY_STRING']; echo getmypid(), ' ', $f ? json_encode([$f(), $f()]) : 'made';",
            functions.join("\n")
        ),
    );
    let reset = fpm.write("reset.php", "<?php echo json_encode(opcache_reset());");
    let want = |i: usize| {
        let one = format!(r#"{{"a":[{i},{{"deep":["text {i}",[1.5,{i}]]}}],"b":[[{i}]]}}"#);
        format!("[{one},{one}]")
    };
    let mut workers = std::collections::BTreeSet::new();
    let mut ask = |q: &str| {
        let got = fpm.get(&main, &[("QUERY_STRING", q)]);
        let (pid, got) = got.split_once(' ').expect("an answer");
        workers.insert(pid.to_owned());
        got.to_owned()
    };
    for round in 0..4 {
        // (What a request compiles and does not call is read from the segment
        // by those after it.)
        assert_eq!(ask(""), "made", "round {round}");
        for _ in 0..2 {
            for i in 0..24 {
                assert_eq!(ask(&format!("f{i}")), want(i), "round {round}");
            }
        }
        assert_eq!(fpm.get(&reset, &[]), "true", "round {round}");
    }
    assert_eq!(ask(""), "made");
    assert_eq!(ask("f3"), want(3));
    assert_eq!(workers.len(), 2, "a worker ended: {workers:?}");
}

/// A request frees what it made at its own end, and what the worker keeps from
/// one to the next is not among a request's blocks: one of those is enough for
/// all pages with blocks of its size to be looked through. The worker writes
/// down what is left (a build with debug assertions), so that a failure says
/// what it is.
#[test]
fn nothing_of_a_request_outlives_it() {
    if oracle().is_some() || !cfg!(debug_assertions) {
        return;
    }
    let list = std::env::temp_dir().join(format!("fpmw-list-{}", std::process::id()));
    let _ = std::fs::remove_file(&list);
    let env = [("BUZZS_LEFT_OF_REQUESTS", list.to_str().unwrap())];
    let fpm = Fpm::with_env(1, "left", &LATE_INI, &env);
    fpm.write("dir/a.txt", "one");
    fpm.write("dir/b.txt", "two");
    fpm.write("page2.php", "<?php function in_the_second_file($a) { static $n = 0; return $n += $a; } in_the_second_file(3);");
    let page = fpm.write("page.php", LEAVES_MUCH);
    let params = [
        (
            "HTTP_COOKIE",
            "of_a_cookie=its%20value; second_cookie=another",
        ),
        ("QUERY_STRING", "of_the_query=its+value&list[]=1&list[]=2"),
    ];
    let first = fpm.get(&page, &params);
    assert!(first.ends_with(" done"), "{first}");
    for _ in 0..12 {
        assert_eq!(fpm.get(&page, &params), first);
    }
    let text = || std::fs::read_to_string(&list).unwrap_or_default();
    let deadline = Instant::now() + Duration::from_secs(10);
    while text().lines().filter(|l| *l == "end").count() < 13 {
        assert!(Instant::now() < deadline, "{}", text());
        std::thread::sleep(Duration::from_millis(20));
    }
    let text = text();
    let _ = std::fs::remove_file(&list);
    let last = text.trim_end().trim_end_matches("end").trim_end();
    let last = last.rsplit_once("end\n").map_or(last, |l| l.1);
    let left: Vec<&str> = last.lines().filter(|l| *l != "end").collect();
    assert_eq!(left, [""; 0], "blocks (their size, what they begin with)");
}

/// What pages of applications do that leaves something behind easily.
const LEAVES_MUCH: &str = r#"<?php
spl_autoload_register(function ($c) { if ($c === 'Made\\Late') { eval('namespace Made; class Late { public $a = [1, 2]; }'); } });
class Goes { public $text; function __destruct() { $this->text = str_repeat('x', 50); } }
header('X-Of-The-Page: some text of a header line');
ini_set('precision', '9'); ini_set('include_path', '.:' . __DIR__ . '/dir'); set_include_path(get_include_path() . ':/tmp');
error_reporting(E_ALL & ~E_NOTICE); $old = error_reporting(0); error_reporting($old);
ini_set('mbstring.substitute_character', 'none'); ini_set('user_agent', 'a user agent of the page'); ini_set('arg_separator.output', '&amp;');
ini_set('session.gc_maxlifetime', '4321'); ini_set('session.save_path', '/tmp'); ini_set('session.name', 'of_the_page');
setlocale(LC_ALL, 'C.UTF-8', 'C'); setlocale(LC_CTYPE, 'C');
session_start(); $_SESSION['n'] = ['kept' => 1]; session_destroy();
$n = 0;
foreach (new RecursiveIteratorIterator(new RecursiveDirectoryIterator(__DIR__ . '/dir', FilesystemIterator::SKIP_DOTS)) as $file) { $n += strlen($file->getFilename()) > 4; }
$ids = array_map(fn($i) => new SplObjectStorage, range(1, 5)); $n += strlen(serialize([new ArrayObject([1, 2]), $ids[0]]));
$n += strlen(strtok('words of a sentence', ' ')) + strlen(strtok(' '));
parse_str('a=1&b[]=2', $parsed); $n += count($parsed) + strlen(http_build_query(['c' => 3, 'd' => [4]]));
$n += filter_has_var(INPUT_COOKIE, 'of_a_cookie') + strlen(filter_input(INPUT_GET, 'of_the_query')) + count($_REQUEST) + strlen($_SERVER['REQUEST_METHOD'] ?? '');
$n += strlen(preg_replace_callback('/(w)(o)/', fn($m) => preg_replace_callback('/o/', fn($m) => 'u', $m[0]), 'words of a word'));
$n += class_exists('Made\\Late') + (new Made\Late)->a[1]; $goes = [new Goes, new Goes]; $goes[0] = null;
$n += strlen(strtolower('SOME Name')) + strlen(mb_strtoupper("gr\u{fc}n")) + strlen(json_encode($goes)) + count(getenv()) * 0;
usort($ids, 'strcmp' === 'x' ? 'strcmp' : fn($a, $b) => spl_object_id($a) <=> spl_object_id($b));
function nested($n) { return $n ? array_map(fn($x) => array_map(fn($y) => nested($n - 1), [1]), [1, 2]) : [1]; } $n += count(nested(5));
for ($i = 0; $i < 200; $i++) $n += preg_match("/[a-z]+(\\d+)x/", str_repeat('abc12 ', 100)); $n += strlen(htmlspecialchars('<a&b>'));
$db = new PDO('sqlite::memory:'); $db->exec('create table t (a)'); $s = $db->prepare('insert into t values (?)'); $s->execute([1]); $n += $db->query('select count(*) from t')->fetchColumn();
register_shutdown_function(function () { echo ' done'; });
$GLOBALS['made_'.'late'] = [$ids, $goes, $file ?? null]; ob_start(); echo $n; ob_end_flush();
include __DIR__ . '/page2.php';"#;

/// `array_search()` makes an index of a long literal array the second time it
/// searches it, and knows it by its address, its length and its ends. (So does
/// `in_array()`, where it is not an opcode with a table of its own.) A worker
/// that gives its scripts up because files were written again frees such
/// arrays, without a restart of the cache, and others then lie in the place of
/// some of them. (Not in a build with debug assertions: it hands out no block
/// of a script given up again.)
#[test]
fn arrays_of_a_script_written_again_are_searched_anew() {
    let fpm = Fpm::start("search", &LATE_INI);
    let page = |round: usize| {
        let functions: Vec<String> = (0..40)
            .map(|i| format!("fn($s) => array_search($s, ['first', 'b', 'c', 'in{round}', 'e{i}', 'f', 'g', 'h', 'last'], true)"))
            .collect();
        format!(
            "<?php $wrong = 0; $n = count(include __DIR__ . '/big.php');
            foreach ([{}] as $i => $has) for ($k = 0; $k < 3; $k++) {{
                if ($has('in{round}') !== 3) $wrong++;
                for ($old = max(0, {round} - 6); $old < {round}; $old++) if ($has('in' . $old) !== false) $wrong++;
            }}
            echo \"{round}: $wrong wrong, $n\";",
            functions.join(",\n")
        )
    };
    for round in 0..16 {
        // (3 MB of arrays: every second round makes the worker start again.)
        let list: Vec<String> = (0..200_000).map(|i| (i ^ round).to_string()).collect();
        fpm.write("big.php", &format!("<?php return [{}];", list.join(",")));
        let page = fpm.write("page.php", &page(round));
        for _ in 0..2 {
            let want = format!("{round}: 0 wrong, 200000");
            assert_eq!(fpm.get(&page, &[]), want);
        }
    }
}

/// A file written again and again makes the worker give its scripts up and
/// read them anew, because of their literal arrays. That happens between two
/// requests only: everything that runs late in one still has the arrays, also
/// of a script first included there, and nothing of it reaches the next one.
#[test]
fn scripts_are_not_given_up_while_a_request_ends() {
    let fpm = Fpm::start("lateend", &LATE_INI);
    let page = fpm.write(
        "page.php",
        r#"<?php
function show(array $b): string { return $b[0] . ':' . count($b[1]) . ':' . $b[1][count($b[1]) - 1] . ':' . $b['k']['a'][0]; }
class Late { public ?Late $own = null; function __construct(public array $b) {} function __destruct() { echo 'destructor ', show($this->b), "\n"; } }
function kept(?array $b = null): array { static $s = ['none']; if ($b) $s = $b; return $s; }
echo 'before ', kept()[0], ' ', json_encode(stream_context_get_options(stream_context_get_default())), "\n";
$b = include __DIR__ . '/big.php';
kept($b);
stream_context_set_default($b['ctx']);
ob_start(fn (string $s): string => $s . 'callback ' . show($b) . "\n");
register_shutdown_function(function () use ($b) {
    echo 'shutdown ', show($b), "\n";
    register_shutdown_function(fn () => print('again ' . show(include __DIR__ . '/late.php') . ' ' . show(kept()) . "\n"));
});
$f = new Fiber(function (array $b) { try { Fiber::suspend(); } finally { echo 'fiber ', show($b), "\n"; } });
$f->start($b);
$g = (function () use ($b) { try { yield $b; } finally { echo 'generator ', show($b), "\n"; } })();
$g->current();
$l = new Late($b);
$cycle = new Late($b); $cycle->own = $cycle;
"#,
    );
    let write = |name: &str, n: usize| {
        let list: Vec<String> = (0..60_000).map(|i| (i ^ n).to_string()).collect();
        let list = list.join(",");
        fpm.write(
            name,
            &format!("<?php return ['{name}{n}', [{list}], 'k' => ['a' => ['in {n}']], 'ctx' => ['http' => ['header' => ['X: {n}']]]];"),
        );
    };
    let memory = || {
        let status = std::fs::read_to_string(format!("/proc/{}/status", fpm.worker())).unwrap();
        let anon = status.lines().find_map(|l| l.strip_prefix("RssAnon:"));
        let kb = anon.and_then(|l| l.trim().strip_suffix(" kB"));
        kb.and_then(|kb| kb.parse::<usize>().ok()).unwrap()
    };
    let mut early = 0;
    for n in 0..48 {
        write("big.php", n);
        write("late.php", n + 100);
        let got = fpm.get(&page, &[]);
        let big = format!("big.php{n}:60000:{}:in {n}", 59_999 ^ n);
        let late = format!("late.php{0}:60000:{1}:in {0}", n + 100, 59_999 ^ (n + 100));
        let mut want = vec![
            "before none []".to_owned(),
            format!("again {late} {big}"),
            format!("destructor {big}"),
        ];
        for what in ["callback", "destructor", "fiber", "generator", "shutdown"] {
            want.push(format!("{what} {big}"));
        }
        let mut got: Vec<&str> = got.lines().collect();
        got.sort_unstable();
        want.sort_unstable();
        assert_eq!(got, want);
        if n == 15 {
            early = memory();
        }
    }
    // (2 MB of arrays a round.)
    let now = memory();
    assert!(now < early + 24 * 1024, "{early} kB, then {now} kB");
}

/// What is preloaded outlives the scripts of the cache, but what it takes
/// from one of them (a constant in its constants, defaults, statics and
/// attributes) is a request's: gone when that script is given up, and the new
/// one's when it was written again.
#[test]
fn preloaded_code_with_arrays_of_a_script_given_up() {
    let dir = std::env::temp_dir().join(format!("php_fpm_prearrays_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("preload.php");
    std::fs::write(
        &file,
        r"<?php
class Pre {
    const LATE = Later::PARTS;
    public static array $shared = Later::PARTS + ['more' => [1]];
    public array $list = Later::PARTS;
    public function __construct(public array $given = Later::PARTS) {}
    public static function seen(?array $more = Later::PARTS): array {
        static $first = [], $calls = 0;
        $was = $first;
        $first = $more;
        return [++$calls, count($was), $more];
    }
}
enum PreCase { case A; const MAP = Later::PARTS; }
#[Attribute] class PreNote { public function __construct(public array $of = []) {} }
#[PreNote(Later::PARTS)] class PreNoted {}
function pre_call(array $a = Later::PARTS): array { return $a; }
",
    )
    .unwrap();
    let preload = format!("opcache.preload={}", file.display());
    let ini = [
        "opcache.validate_timestamps=1",
        "opcache.revalidate_freq=0",
        "opcache.file_update_protection=0",
        &preload,
    ];
    let fpm = Fpm::start("prearrays", &ini);
    let page = fpm.write(
        "page.php",
        r"<?php
require_once __DIR__ . '/later.php';
$p = new Pre;
echo json_encode([Pre::LATE, $p->list, $p->given, Pre::$shared, Pre::seen(), pre_call(), PreCase::MAP,
    (new ReflectionClass('PreNoted'))->getAttributes()[0]->newInstance()->of, (new Pre)->list]);
if (isset($_GET['reset'])) { opcache_reset(); }
",
    );
    for n in 0..4 {
        fpm.write(
            "later.php",
            &format!("<?php class Later {{ const PARTS = ['a' => [1, {n}, ['deep' => 'a text of some length']], 'b' => 'x']; }}"),
        );
        let own = format!(r#""a":[1,{n},{{"deep":"a text of some length"}}],"b":"x""#);
        let want = format!(
            r#"[{{{own}}},{{{own}}},{{{own}}},{{{own},"more":[1]}},[1,0,{{{own}}}],{{{own}}},{{{own}}},{{{own}}},{{{own}}}]"#
        );
        for (i, query) in ["", "", "reset=1", "", "reset=1", "reset=1", ""]
            .iter()
            .enumerate()
        {
            assert_eq!(
                fpm.get(&page, &[("QUERY_STRING", query)]),
                want,
                "file {n}, request {i}"
            );
        }
    }
    let _ = std::fs::remove_dir_all(dir);
}

/// Takes much of everything a worker empties in place for the next request
/// (objects, roots, output buffers, constants, settings, variables, calls with
/// many arguments), or a little of it, and leaves it behind in five ways.
/// (A generator or fiber that waits when the memory limit ends the request
/// keeps what it has; that is left out.)
const LARGE: &str = r#"<?php
$how = $_GET['how'] ?? 'many';
$n = $how === 'few' ? 60 : 12000;
class Node { public $next; public $list = []; function __construct(public $n) { $this->list[] = $this; } }
class Loud { function __destruct() { static $calls = 0; $calls++; } }
gc_disable();
for ($i = 0; $i < $n; $i++) { $o = new Node($i); $o->next = $o; if ($i % 3 == 0) $all[] = $o; unset($o); }
for ($i = 0; $i < $n; $i++) { $a = [$i]; $a[1] = &$a; $b = &$a[1]; unset($a, $b); }
for ($i = 0; $i < $n; $i++) { $GLOBALS["left$i"] = [$i, "text $i", new Loud]; }
for ($i = 0; $i < $n / 4; $i++) { define("LEFT_$i", ["constant $i"]); class_alias('Node', "Alias$i"); }
function all(...$args) { return count($args); }
function names(...$args) { return array_sum(array_filter($args, 'is_int')); }
$r = range(1, $n); $s = all(...$r) + max(...$r) + names(...$r) + count(array_merge(...array_chunk($r, 7))) + call_user_func_array('all', $r);
$s += strlen(sprintf(str_repeat('%d ', $n), ...$r)) + count(compact(...array_map(fn($i) => "left$i", range(0, $n - 1))));
usort($r, fn($a, $b) => $b <=> $a); array_multisort($r);
for ($i = 0; $i < ($how === 'few' ? 5 : 60); $i++) { ob_start(fn($x) => $x); }
foreach (['precision' => 5, 'serialize_precision' => 4, 'date.timezone' => 'Asia/Tokyo', 'include_path' => '/nowhere', 'memory_limit' => '900M', 'zend.enable_gc' => 0, 'mbstring.language' => 'ja', 'user_agent' => 'x', 'default_charset' => 'latin1', 'max_execution_time' => 77] as $k => $v) ini_set($k, $v);
for ($i = 0; $i < 40; $i++) { spl_autoload_register(function ($c) use ($i) {}); set_error_handler(fn() => true); set_exception_handler(function ($e) { echo 'handled ', $e->getMessage(), "\n"; }); register_shutdown_function(function () use ($i, $r) { return $i + count($r); }); $f[] = fopen('php://memory', 'w+'); }
if ($how !== 'memory') {
    $g = (function () use ($all) { try { yield 1; yield 2; } finally { $x = $all[0]; } })(); $g->current();
    $fiber = new Fiber(function () use (&$fiber) { $big = range(1, 3000); Fiber::suspend($big); }); $fiber->start();
}
$w = new WeakMap; foreach ($all as $o) $w[$o] = [$o];
error_reporting(0); setlocale(LC_ALL, 'C'); header('X-Large: 1'); http_response_code(202); $s += count(iterator_to_array(new ArrayIterator($r)));
while ($how !== 'few' && ob_get_level() > 45) ob_end_clean();
echo 'large ', $s, "\n";
if ($how === 'throw') { restore_exception_handler(); set_exception_handler(null); throw new Exception('left'); }
if ($how === 'memory') { while (ob_get_level()) ob_end_flush(); ini_set('memory_limit', (string) (memory_get_usage(true) + 30000000)); $x = str_repeat('x', 90000000); echo 'not reached'; }
if ($how === 'exit') exit(3);
"#;

/// What the last request left would show here.
const LITTLE: &str = r#"<?php
class Own { public $me; static $s = 1; function __construct() { $this->me = $this; } function __destruct() { echo 'd', spl_object_id($this), ' '; } }
function own(...$a) { static $calls = 0; return [++$calls, count($a), $a]; }
$g = gc_status(); echo json_encode([spl_object_id(new stdClass), $g['runs'], $g['collected'], $g['threshold'], $g['roots'], gc_enabled(), ob_get_level(), ini_get('precision'), ini_get('serialize_precision'), date_default_timezone_get(), ini_get('memory_limit'), error_reporting(), ini_get('user_agent'), ini_get('default_charset'), ini_get('max_execution_time'), http_response_code(), headers_list(), count(spl_autoload_functions()), count(get_defined_constants(true)['user'] ?? []), count($GLOBALS), count(get_included_files()), defined('LEFT_1'), class_exists('Node'), class_exists('Alias1'), function_exists('all'), error_get_last(), set_error_handler(null), set_exception_handler(null), 0.1 + 0.2]), "\n";
for ($i = 0; $i < 5; $i++) { $o = new Own; unset($o); }
echo gc_status()['roots'], ' ', gc_collect_cycles(), ' ', json_encode(own(1, 'b', [3])), json_encode(own()), ' '; $x = new Own; echo spl_object_id($x), "\n";
ob_start(fn($s) => strtoupper($s)); echo 'loud ', max(1, 2, 3), ' ', sprintf('%d %s', 4, 'x'), "\n"; ob_end_flush(); define('LEFT_1', 'mine'); echo LEFT_1, ' ', count(get_defined_vars()), "\n";
$r = range(1, 30); $t = own(...$r)[1]; $a = [1]; $a[1] = &$a; unset($a); echo $t, ' ', gc_collect_cycles(), "\n";
"#;

/// A request that took much, then small ones: the tables emptied in place for
/// them are of the size of the last request, and what they hold is this one's
/// alone, whether the blocks are the worker's own by now or the last
/// request's, and with a cache that starts again between them. (A build with
/// debug assertions compares the heap's counts with its lists at every end.)
#[test]
fn small_requests_after_a_large_one() {
    let fpm = Fpm::start("largelittle", &["opcache.validate_timestamps=0"]);
    let large = fpm.write("large.php", LARGE);
    let little = fpm.write("little.php", LITTLE);
    let reset = fpm.write("reset.php", "<?php opcache_reset(); echo 'reset';");
    let worker = fpm.worker();
    let first = fpm.get(&little, &[]);
    assert!(first.contains("LOUD 3 4 X\nmine "), "{first}");
    let memory = || {
        assert_eq!(fpm.worker(), worker, "the worker ended");
        let status = std::fs::read_to_string(format!("/proc/{worker}/status")).unwrap();
        let anon = status.lines().find_map(|l| l.strip_prefix("RssAnon:"));
        let kb = anon.and_then(|l| l.trim().strip_suffix(" kB"));
        kb.and_then(|kb| kb.parse::<usize>().ok()).unwrap()
    };
    let mut early = 0;
    // (More rounds than requests that make the kept heap take over what they
    // leave: 8 with blocks in use, then 64.)
    for round in 0..11 {
        for how in ["many", "few", "throw", "memory", "exit"] {
            let sum = if how == "few" { 2361 } else { 72_138_894 };
            let got = fpm.get(&large, &[("QUERY_STRING", &format!("how={how}"))]);
            assert_eq!(got, format!("large {sum}\n"), "round {round}, {how}");
            for n in 0..2 {
                assert_eq!(fpm.get(&little, &[]), first, "round {round}, {how}, {n}");
            }
        }
        if round % 5 == 4 {
            assert_eq!(fpm.get(&reset, &[]), "reset");
            assert_eq!(fpm.get(&little, &[]), first, "round {round}, reset");
        }
        if round == 5 {
            early = memory();
        }
    }
    let now = memory();
    assert!(now < early + 16 * 1024, "{early} kB, then {now} kB");
}

/// The ops and constant arrays of a script's functions lie once in the
/// segment: what a worker needs of its own to run them is little,
/// and nothing writes to them (`opcache.protect_memory`).
#[test]
fn functions_lie_once_in_the_segment() {
    let ini = [&LATE_INI[..], &["opcache.protect_memory=1"]].concat();
    let fpm = Fpm::start("opblocks", &ini);
    let list: Vec<String> = (0..30_000).map(|i| (i * 7).to_string()).collect();
    let lines: Vec<String> = (0..4_000).map(|i| format!("$x += {i};")).collect();
    let main = fpm.write(
        "main.php",
        &format!(
            "<?php function own() {{
                $s = file_get_contents('/proc/self/smaps_rollup');
                // (Not `Private_Dirty`: the segment's pages count as the only worker's.)
                return (int) trim(substr($s, strpos($s, 'Anonymous:') + 10, 20));
            }}
            function numbers() {{ return [{}]; }}
            function sum($x) {{ {} return $x; }}
            class A {{ function f() {{ return ['a' => ['b' => [1, 2, 'text of it'], 3 => []]]; }} }}
            own(); $before = own(); $a = numbers(); $n = sum(1); $more = own() - $before;
            $last = $a[29999]; $o = (new A)->f(); $o['a']['b'][] = 4;
            echo json_encode([$last, $n, $o, (new A)->f(), empty($_SERVER['QUERY_STRING']) ? 0 : $more]);",
            list.join(","),
            lines.join("\n")
        ),
    );
    let reset = fpm.write("reset.php", "<?php echo json_encode(opcache_reset());");
    let want = r#"[209993,7998001,{"a":{"b":[1,2,"text of it",4],"3":[]}},{"a":{"b":[1,2,"text of it"],"3":[]}},"#;
    for restarted in [false, true] {
        // (The first one compiles them, the second one puts them there.)
        for _ in 0..2 {
            assert_eq!(fpm.get(&main, &[]), format!("{want}0]"));
            fpm.next_worker();
        }
        let got = fpm.get(&main, &[("QUERY_STRING", "own")]);
        let more = got.strip_prefix(want).and_then(|n| n.strip_suffix(']'));
        let more: i64 = more.and_then(|n| n.parse().ok()).expect(&got);
        assert!(more < 100, "{more} KB of its own, restarted: {restarted}");
        assert_eq!(fpm.get(&reset, &[]), "true");
    }
}

/// What a worker makes of the built-in constants and functions in its first
/// requests the master made before it forked: the worker writes to few pages
/// of its own to find a script in the segment and call functions.
#[test]
fn built_in_functions_are_ready_before_the_fork() {
    let fpm = Fpm::start("builtins", &LATE_INI);
    let main = fpm.write(
        "main.php",
        r"<?php function own() {
            $s = file_get_contents('/proc/self/smaps_rollup');
            return (int) trim(substr($s, strpos($s, 'Private_Dirty:') + 14, 20));
        }
        $before = own();
        foreach (get_defined_functions()['internal'] as $f) {
            if (preg_match('/^(str|array_|ctype_|url|raw|html|mb_|md5|base|json|a?sin|a?cos)/', $f)) {
                try { @$f(...range(1, 20)); } catch (Error) {}
            }
        }
        echo $before, ' ', own();",
    );
    // (The first one compiles the script, the third one finds all there is.)
    for _ in 0..2 {
        fpm.get(&main, &[]);
        fpm.next_worker();
    }
    let got = fpm.get(&main, &[]);
    let kb: Vec<i64> = got.split(' ').filter_map(|n| n.parse().ok()).collect();
    // (250 KB of it are the first pages of the kept heap, for each size of
    // a block.)
    assert!(kb.len() == 2 && kb[0] < 1300, "{got} KB of its own");
}

/// Functions are read where the segment has them: a worker needs nothing of
/// its own for one that it does not call.
#[test]
fn functions_are_not_a_workers_own() {
    let fpm = Fpm::start("ownfn", &LATE_INI);
    let functions = |params: &str, ret: &str| -> String {
        let one = |i| format!("function f{i}({params}){ret} {{}}\n");
        "<?php\n".to_owned() + &(0..3000).map(one).collect::<String>()
    };
    let six = "int $one = 1, ?string $two = null, array $three = [], ?Some\\Name $four = null, Other\\Name|bool $five = false, string $six = 'a default'";
    let libs = [
        ("none.php", functions("", "")),
        ("six.php", functions(six, ": ?Third\\Name")),
    ];
    for (name, text) in &libs {
        fpm.write(name, text);
        let main = fpm.write(
            &format!("main-{name}"),
            &format!(
                "<?php function own() {{
                    // (Not `Private_Dirty`: the segment's pages count as the only worker's.)
                    $s = file_get_contents('/proc/self/smaps_rollup');
                    return (int) trim(substr($s, strpos($s, 'Anonymous:') + 10, 20));
                }}
                $before = own(); include '{name}'; echo own() - $before;"
            ),
        );
        // (The first one compiles the scripts, the second one shares the functions.)
        for _ in 0..2 {
            fpm.get(&main, &[]);
            fpm.next_worker();
        }
        // (What is left is the request's table of functions.)
        let own: i64 = fpm.get(&main, &[]).parse().expect("KB");
        assert!(own < 500, "{own} KB of its own for {name}");
    }
}

/// After a restart another function's type lies where one was that took
/// objects of a class; it takes those of the class it names.
#[test]
fn types_at_the_address_of_another_after_a_restart() {
    let fpm = Fpm::start("types", &LATE_INI);
    let script = |ty: &str| {
        format!(
            "<?php class P {{}} class Q {{}} class_alias('P', 'Other');
            function f({ty} $x, $of = 'a default value'): string {{ return get_class($x); }}
            if (empty($_SERVER['QUERY_STRING'])) exit('made');
            for ($i = 0; $i < 4; $i++) {{
                foreach ([new P, new Q] as $o) {{
                    try {{ echo f($o); }} catch (TypeError) {{ echo '-'; }}
                }}
            }}"
        )
    };
    let reset = fpm.write("reset.php", "<?php echo json_encode(opcache_reset());");
    let scripts = [
        (script("P"), "P-P-P-P-"),
        (script("Q"), "-Q-Q-Q-Q"),
        (script("P|Q"), "PQPQPQPQ"),
        (script("Other"), "P-P-P-P-"),
    ];
    for (i, (text, want)) in scripts.iter().cycle().take(12).enumerate() {
        let main = fpm.write("main.php", text);
        assert_eq!(fpm.get(&main, &[]), "made");
        for _ in 0..3 {
            let got = fpm.get(&main, &[("QUERY_STRING", "ask")]);
            assert_eq!(got, *want, "script {i}");
        }
        assert_eq!(fpm.get(&reset, &[]), "true");
    }
}

/// After a restart another script's constant array lies where one was that
/// `in_array()` was asked about, of the same length and with the same ends:
/// what was found out about the first one is not said of it.
#[test]
fn arrays_at_the_address_of_another_after_a_restart() {
    let fpm = Fpm::start("sidx", &LATE_INI);
    let script = |n: i32| {
        let numbers: Vec<String> = (0..20).map(|i| (100 + i * n).to_string()).collect();
        let words: Vec<String> = (0..20).map(|i| format!("'w{:03}'", i * n)).collect();
        let ends = |v: &[String], a: &str, b: &str| format!("{a}, {}, {b}", v.join(", "));
        format!(
            "<?php function numbers() {{ return [{}]; }}
            function words() {{ return ['k' => [{}]]['k']; }}
            if (empty($_SERVER['QUERY_STRING'])) exit('made');
            $r = [];
            for ($i = 0; $i < 4; $i++) {{
                $r[$i] = [array_search(107, numbers(), true), array_search(109, numbers()),
                    in_array(107, numbers(), true), in_array('w007', words(), true),
                    array_search('w009', words())];
            }}
            echo json_encode(array_unique($r, SORT_REGULAR));",
            ends(&numbers, "10", "99"),
            ends(&words, "'a'", "'z'"),
        )
    };
    let reset = fpm.write("reset.php", "<?php echo json_encode(opcache_reset());");
    let scripts = [
        (script(7), r#"[[2,false,true,true,false]]"#),
        (script(9), r#"[[false,2,false,false,2]]"#),
        (script(1), r#"[[8,10,true,true,10]]"#),
    ];
    for (i, (text, want)) in scripts.iter().cycle().take(9).enumerate() {
        let main = fpm.write("main.php", text);
        // (What a request compiles and does not call is read from the segment
        // by those after it.)
        assert_eq!(fpm.get(&main, &[]), "made");
        for _ in 0..3 {
            let got = fpm.get(&main, &[("QUERY_STRING", "ask")]);
            assert_eq!(got, *want, "script {i}");
        }
        assert_eq!(fpm.get(&reset, &[]), "true");
    }
}

/// Asks until both workers of `fpm` answered three times: `main` ends its
/// answer with a space and its process. (The one that compiled a script has
/// functions of its own, the other one those in the segment.)
fn from_both(fpm: &Fpm, main: &Path, want: &str) {
    let mut answers = std::collections::HashMap::<String, u32>::new();
    for _ in 0..500 {
        let got = fpm.get(main, &[("QUERY_STRING", "ask")]);
        let (got, worker) = got.rsplit_once(' ').expect(&got);
        assert_eq!(got, want);
        *answers.entry(worker.to_owned()).or_default() += 1;
        if answers.len() == 2 && answers.values().all(|&n| n > 2) {
            return;
        }
    }
    panic!("one worker answers: {answers:?}");
}

/// After a restart other functions lie where those of a script were, with the
/// same names and numbers: calls by name, methods, closures and static
/// variables are those of the script that runs, and nothing writes to them.
#[test]
fn functions_at_the_address_of_another_after_a_restart() {
    let ini = [&LATE_INI[..], &["opcache.protect_memory=1"]].concat();
    let fpm = Fpm::with_workers(2, "fnaddr", &ini);
    let lib = |n: u32| {
        format!(
            "<?php trait T {{ function t() {{ static $n = {n}; return $n++; }} }}
            class A {{ use T;
                function m(int $x = {n}) {{ return $x + {n}; }}
                static function s(...$of) {{ return count($of) * {n}; }}
                function __toString(): string {{ return 'a{n}'; }}
                function many() {{ $a = $b = $c = $d = $e = $f = $g = $h = {n}; $i{n} = 2;
                    return array_sum(get_defined_vars()) . count(compact('a', 'i{n}')); }}
            }}
            function f($x) {{ static $calls = 0; $calls += {n}; return $x . $calls; }}
            function g() {{ return array_map(fn ($x) => $x * {n}, [1, 2]); }}
            function h() {{ static $f; $f ??= function () {{ static $n = {n}; return $n++; }}; return $f; }}"
        )
    };
    let main = fpm.write(
        "main.php",
        "<?php include 'lib.php';
        if (empty($_SERVER['QUERY_STRING'])) exit('made');
        $r = []; $f = 'f'; $a = new A; $m = 'm';
        for ($i = 0; $i < 3; $i++) {
            $r[] = [f('x'), $f('y'), implode(',', g()), $a->m(), $a->$m(1), [new A, 't'](),
                A::s(1, 2), \"$a\", $a->many(), h()(), call_user_func('A::s', 1),
                (new ReflectionFunction('f'))->getStaticVariables()['calls']];
        }
        echo json_encode($r), ' ', getmypid();",
    );
    let reset = fpm.write("reset.php", "<?php echo json_encode(opcache_reset());");
    let want = |n: u32| {
        let row = |i: u32| {
            format!(
                r#"["x{}","y{}","{n},{}",{},{},{},{},"a{n}","{}2",{},{n},{}]"#,
                n * (2 * i + 1),
                n * (2 * i + 2),
                2 * n,
                2 * n,
                n + 1,
                n + i,
                2 * n,
                8 * n + 2,
                n + i,
                n * (2 * i + 2),
            )
        };
        format!("[{}]", [row(0), row(1), row(2)].join(","))
    };
    for n in [3, 5, 7, 3, 4, 9] {
        fpm.write("lib.php", &lib(n));
        assert_eq!(fpm.get(&main, &[]), "made");
        from_both(&fpm, &main, &want(n));
        assert_eq!(fpm.get(&reset, &[]), "true");
    }
}

/// A script that changes while its functions run: closures and objects of the
/// old one stay what they were in that request, the next has the new one.
#[test]
fn a_script_invalidated_while_its_functions_run() {
    let ini = [&LATE_INI[..], &["opcache.protect_memory=1"]].concat();
    let fpm = Fpm::with_workers(2, "fninval", &ini);
    let lib = |n: u32| {
        format!(
            "<?php return [function ($then) {{ static $n = {n}; $then(); return $n++ + {n}; }},
                new class {{ function m() {{ return {n}; }} function late() {{ return -{n}; }} }}];"
        )
    };
    let main = fpm.write(
        "main.php",
        "<?php [$f, $o] = include 'lib.php'; $new = null; $r = [$f(fn () => 0), $o->m()];
        $r[] = $f(function () use (&$new) {
            if ($_SERVER['QUERY_STRING'] != 'change') return;
            rename(__DIR__ . '/next.php', __DIR__ . '/lib.php');
            opcache_invalidate(__DIR__ . '/lib.php', true);
            $new = include 'lib.php';
        });
        $r[] = $o->late(); $r[] = $f(fn () => 0);
        if ($new) { $r[] = $new[0](fn () => 0); $r[] = $new[1]->late(); }
        echo json_encode($r), ' ', getmypid();",
    );
    fpm.write("lib.php", &lib(1));
    for n in 1..9 {
        let old = format!("[{},{n},{},{},{}", 2 * n, 2 * n + 1, -(n as i32), 2 * n + 2);
        from_both(&fpm, &main, &format!("{old}]"));
        let next = n + 1;
        fpm.write("next.php", &lib(next));
        let got = fpm.get(&main, &[("QUERY_STRING", "change")]);
        let (got, _) = got.rsplit_once(' ').expect(&got);
        assert_eq!(got, format!("{old},{},-{next}]", 2 * next));
    }
}

/// Preloaded functions are there after a restart as before it, also those of a
/// script the preloading had put into the segment.
#[test]
fn preloaded_functions_outlive_what_a_restart_gives_up() {
    let src = std::env::temp_dir().join(format!("fpmw-prelib-src-{}", std::process::id()));
    std::fs::create_dir_all(&src).unwrap();
    let src = std::fs::canonicalize(src).unwrap();
    // (Not declared when it is compiled, but when it is run.)
    let lib = "<?php if (!function_exists('late')) {
        function late($x) { $a = [10, 11, 12, 13, 14, 15, 16, 17, 18, 'k' => ['nested', [1.5, 'text of it']]];
            return [array_search($x, $a, true), $a['k'][1][1], count($a)]; }
        class Late { const L = ['one' => [1, 2, 3], 'two' => 'a constant']; function f() { return self::L + ['three' => [4]]; } } }";
    std::fs::write(src.join("lib.php"), lib).unwrap();
    std::fs::write(
        src.join("preload.php"),
        "<?php opcache_compile_file(__DIR__ . '/lib.php'); require_once __DIR__ . '/lib.php';",
    )
    .unwrap();
    let preload = format!("opcache.preload={}", src.join("preload.php").display());
    let ini = [&LATE_INI[..], &[&preload]].concat();
    let fpm = Fpm::with_workers(2, "prelib", &ini);
    let reset = fpm.write("reset.php", "<?php echo json_encode(opcache_reset());");
    for round in 0..4 {
        let main = fpm.write(
            "main.php",
            &format!(
                "<?php function own() {{ return [{round}, 9, 8, 7, 6, 5, 4, 3, ['{round}' => 'other text']]; }}
                echo json_encode([late(13), late(15), (new Late)->f(), in_array({round}, own(), true)]);"
            ),
        );
        for _ in 0..8 {
            assert_eq!(
                fpm.get(&main, &[]),
                r#"[[3,"text of it",10],[5,"text of it",10],{"one":[1,2,3],"two":"a constant","three":[4]},true]"#,
                "round {round}"
            );
        }
        assert_eq!(fpm.get(&reset, &[]), "true");
    }
    let _ = std::fs::remove_dir_all(src);
}
