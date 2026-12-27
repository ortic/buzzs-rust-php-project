// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! `opcache.huge_code_pages=1`: the program's code lies on 2 MiB pages
//! afterwards, at the addresses it had, in `php`, `php -S`, `php-cgi` and
//! `php-fpm` (there in the master, whose workers share it), and nothing a
//! script prints changes. Every process here runs under a seccomp filter
//! that kills it when it asks for memory that is writable and executable at
//! once. The warnings are those of `/usr/bin/php8.5`.
//!
//! Kernels without transparent huge pages: the tests say `SKIPPED`.
#![cfg(target_os = "linux")]

use std::net::TcpStream;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

const HUGE: usize = 2 * 1024 * 1024;

/// Makes `mmap()`, `mprotect()` and `pkey_mprotect()` with both
/// `PROT_WRITE` and `PROT_EXEC` end the process (SIGSYS), also in the
/// processes it starts. Async-signal-safe: for `pre_exec`.
fn refuse_writable_code() -> std::io::Result<()> {
    const LOAD: u16 = (libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16;
    const EQUAL: u16 = (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16;
    const AND: u16 = (libc::BPF_ALU | libc::BPF_AND | libc::BPF_K) as u16;
    const RETURN: u16 = (libc::BPF_RET | libc::BPF_K) as u16;
    let op = |code, jt, jf, k| libc::sock_filter { code, jt, jf, k };
    let both = (libc::PROT_WRITE | libc::PROT_EXEC) as u32;
    // `seccomp_data`: the number at 0, the third argument at 32 (its low
    // half: both architectures are little-endian).
    let filter = [
        op(LOAD, 0, 0, 0),
        op(EQUAL, 3, 0, libc::SYS_mmap as u32),
        op(EQUAL, 2, 0, libc::SYS_mprotect as u32),
        op(EQUAL, 1, 0, libc::SYS_pkey_mprotect as u32),
        op(RETURN, 0, 0, libc::SECCOMP_RET_ALLOW),
        op(LOAD, 0, 0, 32),
        op(AND, 0, 0, both),
        op(EQUAL, 0, 1, both),
        op(RETURN, 0, 0, libc::SECCOMP_RET_KILL_PROCESS),
        op(RETURN, 0, 0, libc::SECCOMP_RET_ALLOW),
    ];
    let program = libc::sock_fprog {
        len: filter.len() as u16,
        filter: filter.as_ptr().cast_mut(),
    };
    // SAFETY: two plain system calls; the kernel copies the filter, which
    // lives until they return.
    let ok = unsafe {
        libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) == 0
            && libc::prctl(
                libc::PR_SET_SECCOMP,
                libc::SECCOMP_MODE_FILTER,
                &raw const program,
            ) == 0
    };
    if ok {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// The binary under the name `name`, which chooses the SAPI.
fn sapi(name: &str) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_php"));
    c.arg0(name);
    // SAFETY: only system calls between fork and exec.
    unsafe { c.pre_exec(refuse_writable_code) };
    c
}

fn php(args: &[&str]) -> Output {
    sapi("php").arg("-n").args(args).output().unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// A mapping of `/proc/PID/smaps`.
#[derive(Debug, Default)]
struct Area {
    start: usize,
    end: usize,
    rights: String,
    /// Whether there is no file behind it.
    anonymous: bool,
    name: String,
    /// `AnonHugePages`, in bytes.
    huge: usize,
    /// `Private_Dirty`, in bytes.
    private: usize,
}

fn areas(smaps: &str) -> Vec<Area> {
    let mut all: Vec<Area> = Vec::new();
    for line in smaps.lines() {
        let mut words = line.split_whitespace();
        let first = words.next().unwrap_or_default();
        if let Some(key) = first.strip_suffix(':') {
            let mut bytes = || {
                words
                    .next()
                    .and_then(|n| n.parse::<usize>().ok())
                    .unwrap_or(0)
                    * 1024
            };
            if let Some(area) = all.last_mut() {
                match key {
                    "AnonHugePages" => area.huge = bytes(),
                    "Private_Dirty" => area.private = bytes(),
                    _ => {}
                }
            }
        } else if let Some((start, end)) = first.split_once('-') {
            let hex = |s| usize::from_str_radix(s, 16).unwrap();
            let rights = words.next().unwrap_or_default().to_owned();
            // The offset, the device, the inode, the name.
            let inode = words.nth(2).unwrap_or_default();
            all.push(Area {
                start: hex(start),
                end: hex(end),
                rights,
                anonymous: inode == "0",
                name: words.collect::<Vec<_>>().join(" "),
                ..Area::default()
            });
        }
    }
    all
}

/// The moved code in `smaps`: executable, anonymous, whole huge pages, and
/// at least one of them really one.
fn moved_code(smaps: &str) -> Option<Area> {
    let all = areas(smaps);
    assert!(all.len() > 10, "{smaps}");
    for a in &all {
        assert!(
            !(a.rights.contains('w') && a.rights.contains('x')),
            "writable and executable: {a:?}"
        );
    }
    all.into_iter().find(|a| {
        a.rights == "r-xp"
            && a.anonymous
            && (a.name.is_empty() || a.name == "[anon:zend_huge_code_pages]")
            && a.start % HUGE == 0
            && a.end % HUGE == 0
            && a.huge > 0
    })
}

fn smaps_of(pid: u32) -> String {
    std::fs::read_to_string(format!("/proc/{pid}/smaps")).unwrap_or_default()
}

/// Whether the kernel gives transparent huge pages to who asks for them;
/// says so when it does not.
fn kernel_has_huge_pages(test: &str) -> bool {
    let setting = std::fs::read_to_string("/sys/kernel/mm/transparent_hugepage/enabled");
    let has = setting.is_ok_and(|s| !s.contains("[never]"));
    if !has {
        eprintln!("SKIPPED {test}: this kernel has no transparent huge pages");
    }
    has
}

/// A child process, killed on drop.
struct Proc(Child);

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn wait_until(what: &str, ready: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !ready() {
        assert!(Instant::now() < deadline, "{what} did not get ready");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The processes `pid` forked.
fn children_of(pid: u32) -> Vec<u32> {
    std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children"))
        .unwrap_or_default()
        .split_whitespace()
        .filter_map(|p| p.parse().ok())
        .collect()
}

/// A process and those it forked have the code at the same place, on the
/// same huge pages: the children have no copy of their own.
fn assert_shared_with_children(parent: u32, wanted: usize) {
    wait_until("the children", || children_of(parent).len() >= wanted);
    let code = moved_code(&smaps_of(parent)).expect("the parent's code is on huge pages");
    for child in children_of(parent) {
        let theirs = moved_code(&smaps_of(child)).expect("the child's code is on huge pages");
        assert_eq!((code.start, code.end), (theirs.start, theirs.end));
        assert_eq!(theirs.private, 0, "the child's own copy: {theirs:?}");
    }
}

const ON: &str = "opcache.huge_code_pages=1";

#[test]
fn the_code_lies_on_huge_pages_in_the_cli() {
    let show = "echo file_get_contents('/proc/self/smaps');";
    let off = php(&["-r", show]);
    assert!(moved_code(&text(&off.stdout)).is_none());
    if !kernel_has_huge_pages("the_code_lies_on_huge_pages_in_the_cli") {
        return;
    }
    for more in [&[][..], &["-d", "opcache.enable=0"]] {
        let on = php(&[&["-d", ON][..], more, &["-r", show]].concat());
        assert!(on.status.success(), "{on:?}");
        assert_eq!(text(&on.stderr), "");
        let maps = text(&on.stdout);
        assert!(maps.starts_with(|c: char| c.is_ascii_hexdigit()), "{maps}");
        let code = moved_code(&maps).unwrap_or_else(|| panic!("{maps}"));
        assert!(code.end - code.start >= HUGE);
    }
}

/// php-src: off unless it is set, and reported as it is set.
#[test]
fn the_configuration_reports_the_setting() {
    let show = "var_dump(opcache_get_configuration()['directives']['opcache.huge_code_pages'], ini_get('opcache.huge_code_pages'), ini_set('opcache.huge_code_pages', '1'));";
    let off = php(&["-r", show]);
    assert_eq!(
        text(&off.stdout),
        "bool(false)\nstring(1) \"0\"\nbool(false)\n"
    );
    let on = php(&["-d", ON, "-r", show]);
    assert_eq!(
        text(&on.stdout),
        "bool(true)\nstring(1) \"1\"\nbool(false)\n"
    );
}

/// Output, uncaught exceptions with their traces, regular expressions,
/// sorting with callbacks and a loop hot enough for the JIT: the same with
/// the setting and without it.
#[test]
fn scripts_print_the_same() {
    let dir = std::env::temp_dir().join(format!("phprust-huge-code-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("same.php");
    std::fs::write(
        &file,
        r#"<?php
class A { function m(int $n) { return $n ? $this->m($n - 1) : throw new LogicException("deep"); } }
$sum = 0;
for ($i = 0; $i < 300000; $i++) { $sum += $i % 7; }
echo $sum, "\n";
$words = explode(' ', 'pages of two megabytes hold the code');
usort($words, fn($a, $b) => strlen($a) <=> strlen($b) ?: strcmp($a, $b));
echo implode(',', $words), "\n", preg_replace('/(\w)(\w*)/', '$2$1', 'huge code pages'), "\n";
try { (new A)->m(3); } catch (LogicException $e) { echo $e->getTraceAsString(), "\n"; }
try { intdiv(1, 0); } catch (DivisionByZeroError $e) { echo $e->getMessage(), "\n"; }
echo $undefined;
(new A)->m(2);
"#,
    )
    .unwrap();
    let file = file.display().to_string();
    let off = php(&[&file]);
    let on = php(&["-d", ON, &file]);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(text(&off.stdout).contains("Uncaught LogicException: deep"));
    assert_eq!(text(&off.stdout), text(&on.stdout));
    assert_eq!(text(&off.stderr), text(&on.stderr));
    assert_eq!(off.status.code(), Some(255));
    assert_eq!(on.status.code(), Some(255));
}

/// Started through `ld.so`, `/proc/self/exe` is not the program: php-src
/// warns and runs on (expected output: php8.5).
#[test]
fn what_cannot_be_found_is_a_warning() {
    let loader = "/lib64/ld-linux-x86-64.so.2";
    if !std::path::Path::new(loader).exists() {
        eprintln!("SKIPPED what_cannot_be_found_is_a_warning: no {loader}");
        return;
    }
    let message = "Zend OPcache: opcache.huge_code_pages: program section not found in Unknown";
    let run = |more: &[&str]| {
        let o = Command::new(loader)
            .arg(env!("CARGO_BIN_EXE_php"))
            .args(["-n", "-d", ON])
            .args(more)
            .args(["-r", "echo \"x\\n\"; var_dump(error_get_last());"])
            .output()
            .unwrap();
        (text(&o.stdout), text(&o.stderr))
    };
    assert_eq!(
        run(&[]),
        (
            format!("\nWarning: {message} on line 0\nx\nNULL\n"),
            String::new()
        )
    );
    assert_eq!(
        run(&["-d", "display_errors=0"]),
        (
            "x\nNULL\n".to_owned(),
            format!("PHP Warning:  {message} on line 0\n")
        )
    );
    assert_eq!(
        run(&["-d", "error_reporting=0"]),
        ("x\nNULL\n".to_owned(), String::new())
    );
}

#[test]
fn the_workers_of_the_built_in_server_share_the_code() {
    if !kernel_has_huge_pages("the_workers_of_the_built_in_server_share_the_code") {
        return;
    }
    let port = std::net::UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let server = Proc(
        sapi("php")
            .args(["-n", "-d", ON, "-S"])
            .arg(format!("127.0.0.1:{port}"))
            .env("PHP_CLI_SERVER_WORKERS", "2")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    wait_until("php -S", || TcpStream::connect(("127.0.0.1", port)).is_ok());
    assert_shared_with_children(server.0.id(), 2);
}

#[test]
fn the_workers_of_fpm_share_the_code() {
    if !kernel_has_huge_pages("the_workers_of_fpm_share_the_code") {
        return;
    }
    let dir = std::env::temp_dir().join(format!("phprust-huge-fpm-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (conf, socket): (PathBuf, PathBuf) = (dir.join("fpm.conf"), dir.join("s"));
    std::fs::write(
        &conf,
        format!(
            "[global]\nerror_log = {d}/log\n[www]\nlisten = {d}/s\npm = static\npm.max_children = 2\n",
            d = dir.display()
        ),
    )
    .unwrap();
    let master = Proc(
        sapi("php-fpm")
            .args(["-n", "-F", "-R", "-d", ON, "-y"])
            .arg(&conf)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    wait_until("php-fpm", || UnixStream::connect(&socket).is_ok());
    assert_shared_with_children(master.0.id(), 2);
    drop(master);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cgi_moves_its_code_too() {
    if !kernel_has_huge_pages("cgi_moves_its_code_too") {
        return;
    }
    let dir = std::env::temp_dir().join(format!("phprust-huge-cgi-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("maps.php");
    std::fs::write(&file, "<?php readfile('/proc/self/smaps');").unwrap();
    let out = sapi("php-cgi")
        .args(["-n", "-q", "-d", ON])
        .arg(&file)
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        moved_code(&text(&out.stdout)).is_some(),
        "{}",
        text(&out.stdout)
    );
}

/// The move under threads that run the code meanwhile, then panics,
/// unwinding and symbolized backtraces through the moved code. In a process
/// of its own: this test binary again.
#[test]
fn panics_and_backtraces_go_through_moved_code() {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    const CHILD: &str = "PHPRUST_HUGE_CODE_CHILD";
    let name = "panics_and_backtraces_go_through_moved_code";
    if std::env::var_os(CHILD).is_none() {
        if !kernel_has_huge_pages(name) {
            return;
        }
        let mut c = Command::new(std::env::current_exe().unwrap());
        c.args([name, "--nocapture"]).env(CHILD, "1");
        // SAFETY: only system calls between fork and exec.
        unsafe { c.pre_exec(refuse_writable_code) };
        let o = c.output().unwrap();
        assert!(
            o.status.success() && text(&o.stdout).contains("moved, 3 threads went on"),
            "{o:?}"
        );
        return;
    }
    static STOP: AtomicBool = AtomicBool::new(false);
    static ROUNDS: AtomicU64 = AtomicU64::new(0);
    let threads: Vec<_> = (0..3u64)
        .map(|n| {
            std::thread::spawn(move || {
                while !STOP.load(Ordering::Relaxed) {
                    let words: Vec<String> = (n..n + 50).map(|i| format!("{i:03}")).collect();
                    let sum: u64 = words.iter().map(|w| w.parse::<u64>().unwrap()).sum();
                    assert_eq!(sum, 50 * n + 1225);
                    ROUNDS.fetch_add(1, Ordering::Relaxed);
                }
            })
        })
        .collect();
    while ROUNDS.load(Ordering::Relaxed) < 100 {
        std::thread::yield_now();
    }
    assert_eq!(
        php_ext_opcache::huge_code::move_code_to_huge_pages(),
        Vec::<String>::new()
    );
    let after = ROUNDS.load(Ordering::Relaxed);
    let code = moved_code(&smaps_of(std::process::id())).expect("moved");
    assert!(code.end - code.start >= HUGE);
    while ROUNDS.load(Ordering::Relaxed) < after + 300 {
        std::thread::yield_now();
    }

    #[inline(never)]
    fn a_frame_to_look_for(n: u32) -> String {
        if n == 0 {
            std::backtrace::Backtrace::force_capture().to_string()
        } else {
            a_frame_to_look_for(n - 1) + " "
        }
    }
    let trace = a_frame_to_look_for(3);
    assert!(trace.matches("a_frame_to_look_for").count() >= 4, "{trace}");
    for n in 0..10 {
        let caught = std::panic::catch_unwind(|| {
            let kept = vec![n; 3];
            assert!(kept.len() > 5, "too short {n}");
        });
        let message = *caught.unwrap_err().downcast::<String>().unwrap();
        assert_eq!(message, format!("too short {n}"));
    }
    STOP.store(true, Ordering::Relaxed);
    for t in threads {
        t.join().unwrap();
    }
    println!("moved, 3 threads went on");
}
