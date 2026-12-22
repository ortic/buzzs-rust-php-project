// Derived from php-src sapi/cli/php_cli.c. Similarity metric to original: 23%
//   Copyright © The PHP Group and Contributors.
//   Author: Edin Kadribasic <edink@php.net>
//           Marcus Boerger <helly@php.net>
//           Johannes Schlueter <johannes@php.net>
//           Parts based on CGI SAPI Module by
//           Rasmus Lerdorf, Stig Bakken and Zeev Suraski
// Rust port: Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// SPDX-License-Identifier: BSD-3-Clause
//! The `php` command line interface (`sapi/cli/php_cli.c`).

#[path = "cgi/main.rs"]
mod cgi;
mod config;
mod embedded;
mod extensions;
#[path = "fpm/main.rs"]
mod fpm;
mod getopt;
mod main_stack;
mod memcap;
mod preload;
mod proctitle;
mod sapi;
mod startup;

use config::Config;
use getopt::{GetOpt, INVALID, OPTIONS};
use php_runtime::{Value, ZStr};
use php_vm::{Throw, Vm, VmOptions};
use std::io::{Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};

/// `php_build_date` (`__DATE__ " " __TIME__` of the build).
pub(crate) const BUILD_DATE: &str = env!("PHP_CLI_BUILD_DATE");

use main_stack::VM_STACK;

/// `php_cli_usage()`.
fn usage(argv0: &[u8]) -> Vec<u8> {
    let prog: &[u8] = match argv0.iter().rposition(|&c| c == b'/') {
        Some(p) => &argv0[p + 1..],
        None => b"php",
    };
    let prog = String::from_utf8_lossy(prog);
    format!(
        "Usage: {prog} [options] [-f] <file> [--] [args...]
   {prog} [options] -r <code> [--] [args...]
   {prog} [options] [-B <begin_code>] -R <code> [-E <end_code>] [--] [args...]
   {prog} [options] [-B <begin_code>] -F <file> [-E <end_code>] [--] [args...]
   {prog} [options] -S <addr>:<port> [-t docroot] [router]
   {prog} [options] -- [args...]
   {prog} [options] -a

  -a               Run as interactive shell (requires readline extension)
  -c <path>|<file> Look for php.ini file in this directory
  -C               Do not chdir to the script's directory (no-op in CLI)
  -n               No configuration (ini) files will be used
  -d foo[=bar]     Define INI entry foo with value 'bar'
  -e               Generate extended information for debugger/profiler
  -f <file>        Parse and execute <file>.
  -h               This help
  -i               PHP information
  -l               Syntax check only (lint)
  -m               Show compiled in modules
  -q               Do not output HTTP headers (no-op in CLI)
  -r <code>        Run PHP <code> without using script tags <?..?>
  -B <begin_code>  Run PHP <begin_code> before processing input lines
  -R <code>        Run PHP <code> for every input line
  -F <file>        Parse and execute <file> for every input line
  -E <end_code>    Run PHP <end_code> after processing all input lines
  -H               Hide any passed arguments from external tools.
  -S <addr>:<port> Run with built-in web server.
  -t <docroot>     Specify document root <docroot> for built-in web server.
  -s               Output HTML syntax highlighted source.
  -v               Version number
  -w               Output source with stripped comments and whitespace.

  args...          Arguments passed to script. Use -- args when first argument
                   starts with - or script is read from stdin

  --ini            Show configuration file names
  --ini=diff       Show INI entries that differ from the built-in default

  --rf <name>      Show information about function <name>.
  --rc <name>      Show information about class <name>.
  --re <name>      Show information about extension <name>.
  --rz <name>      Show information about Zend extension <name>.
  --ri <name>      Show configuration for extension <name>.

  --repeat <count> Repeat script execution <count> times.
                   For internal purposes only.

"
    )
    .into_bytes()
}

/// `php_get_version()`: the PHP line, then `get_zend_version()`, the
/// engine line followed by one `zend_append_version_info()` line per
/// started `zend_extension`. opcache is always built in and its
/// `accel_startup` always succeeds (ext/opcache/ZendAccelerator.c
/// `opcache_extension_entry`), so its line is always there.
fn version_banner() -> String {
    format!(
        "PHP {} (cli) (built: {BUILD_DATE}) (NTS)\nCopyright \u{a9} The PHP Group and Contributors\nZend Engine v{}, Copyright \u{a9} Zend by Perforce\n    with Zend OPcache v{}, Copyright \u{a9}, by Zend by Perforce\n",
        php_vm::PHP_VERSION,
        php_vm::ZEND_VERSION,
        php_vm::PHP_VERSION
    )
}

/// A reference into libstdc++, so that the linker records the library in
/// this binary's own `DT_NEEDED` list (`--as-needed` drops a library nothing
/// refers to); `build.rs` names it right after libc. libstdc++ is loaded
/// anyway (ICU is C++), but as a dependency of a dependency it came 41st in
/// the dynamic linker's search scope, behind every other library, and the
/// 1 900 start-up symbol lookups that resolve to it walked all of them
/// first. Named here it comes 2nd: about 3 M fewer instructions per start
/// (`perf/README.md`, "Startup").
#[cfg(not(target_feature = "crt-static"))]
#[used]
static LIBSTDCXX_IS_NEEDED: Demangle = __cxa_demangle;

#[cfg(not(target_feature = "crt-static"))]
/// `abi::__cxa_demangle` of libstdc++'s `<cxxabi.h>`; declared only for
/// [`LIBSTDCXX_IS_NEEDED`], never called.
type Demangle = unsafe extern "C" fn(
    *const std::ffi::c_char,
    *mut std::ffi::c_char,
    *mut usize,
    *mut std::ffi::c_int,
) -> *mut std::ffi::c_char;

#[cfg(not(target_feature = "crt-static"))]
extern "C" {
    fn __cxa_demangle(
        mangled: *const std::ffi::c_char,
        buf: *mut std::ffi::c_char,
        len: *mut usize,
        status: *mut std::ffi::c_int,
    ) -> *mut std::ffi::c_char;
}

php_memlimit::install_global_allocator!();

/// An allocation crossed the hard ceiling above `memory_limit`: PHP's
/// message on stderr, then exit 137 without unwinding.
fn hard_limit(e: php_memlimit::HardLimitExceeded) -> ! {
    php_vm::write_hard_limit_error(&e);
    // SAFETY: `_exit` terminates the process immediately; nothing here
    // relies on destructors or atexit handlers (PHP does the same).
    unsafe { libc::_exit(137) }
}

fn is_multicall_mode(base: &[u8], prefix: &[u8]) -> bool {
    base.strip_prefix(prefix).is_some_and(|rest| {
        rest.is_empty() || rest[0].is_ascii_digit() || rest[0] == b'-' || rest[0] == b'.'
    })
}

fn main() {
    // Multicall dispatch on `argv[0]` basename (or `PHP_MULTICALL_MODE` from
    // `php-shims`, needed when Valgrind rewrites `argv[0]` on `execve`) so
    // `php-cgi`, `php-fpm`, and `php-server` share one compiled engine binary
    // instead of four fat-LTO links. Unset `PHP_MULTICALL_MODE` immediately
    // while still single-threaded so PHP code and child processes never see it.
    let env_mode = std::env::var_os("PHP_MULTICALL_MODE");
    if env_mode.is_some() {
        // SAFETY: first statement in `main()`, single-threaded process.
        unsafe { std::env::remove_var("PHP_MULTICALL_MODE") };
    }
    let dispatch = env_mode.or_else(|| std::env::args_os().next());
    if let Some(arg0) = dispatch {
        let bytes = arg0.as_bytes();
        let base = match bytes.iter().rposition(|&b| b == b'/') {
            Some(i) => &bytes[i + 1..],
            None => bytes,
        };
        if is_multicall_mode(base, b"php-cgi") {
            cgi::main();
            return;
        }
        if is_multicall_mode(base, b"php-fpm") {
            fpm::main();
            return;
        }
        #[cfg(feature = "fast")]
        if is_multicall_mode(base, b"php-server") {
            let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
            std::process::exit(php_server::main(&args, extensions::all));
        }
    }
    let argv: Vec<Vec<u8>> = std::env::args_os().map(OsStringExt::into_vec).collect();
    // php-src's huge pages: only with USE_ZEND_ALLOC_HUGE_PAGES set (first,
    // before the heap grows).
    php_memlimit::set_huge_pages(php_memlimit::huge_pages_from_env(
        std::env::var_os("USE_ZEND_ALLOC_HUGE_PAGES")
            .as_deref()
            .map(std::os::unix::ffi::OsStrExt::as_bytes),
    ));
    let on_main_thread = main_stack::ensure(&argv);
    memcap::limit_memory();
    php_memlimit::set_hard_limit_handler(hard_limit);
    php_memlimit::set_tracked(php_memlimit::tracked_from_env(
        std::env::var_os("USE_ZEND_ALLOC")
            .as_deref()
            .map(OsStrExt::as_bytes),
        std::env::var_os("USE_TRACKED_ALLOC")
            .as_deref()
            .map(OsStrExt::as_bytes),
    ));
    #[cfg(unix)]
    // SAFETY: ignoring SIGPIPE like php_cli.c, so writes to a closed pipe
    // fail with EPIPE instead of killing the process.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
    if on_main_thread {
        finish(do_php_cli(&argv));
    }
    // Fallback: a dedicated VM thread.  Signals are blocked on the main
    // thread so process-directed ones reach the VM thread, and the VM
    // thread ends the process itself — also in a `pcntl_fork()` child,
    // where it is the only thread left.
    let old = block_all_signals();
    let vm_thread = std::thread::Builder::new()
        .stack_size(usize::try_from(VM_STACK).unwrap_or(usize::MAX))
        .spawn(move || {
            restore_signal_mask(&old);
            finish(do_php_cli(&argv))
        });
    match vm_thread {
        Ok(h) => {
            let _ = h.join();
            finish(255)
        }
        Err(_) => finish(255),
    }
}

/// Flushes the standard streams and ends the process with `status`.
fn finish(status: i32) -> ! {
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    std::process::exit(status)
}

/// Blocks every signal on the calling thread; returns the previous mask.
fn block_all_signals() -> libc::sigset_t {
    // SAFETY: sigset_t is plain data; sigfillset/pthread_sigmask only
    // write the sets we own.
    unsafe {
        let mut all: libc::sigset_t = std::mem::zeroed();
        let mut old: libc::sigset_t = std::mem::zeroed();
        libc::sigfillset(&raw mut all);
        libc::pthread_sigmask(libc::SIG_BLOCK, &raw const all, &raw mut old);
        old
    }
}

/// Restores a mask saved by [`block_all_signals`] on the calling thread.
fn restore_signal_mask(old: &libc::sigset_t) {
    // SAFETY: pthread_sigmask only reads the set we pass.
    unsafe {
        libc::pthread_sigmask(
            libc::SIG_SETMASK,
            std::ptr::from_ref(old),
            std::ptr::null_mut(),
        );
    }
}

fn out(bytes: &[u8]) {
    let mut o = std::io::stdout();
    let _ = o.write_all(bytes);
    let _ = o.flush();
}

fn err(bytes: &[u8]) {
    let _ = std::io::stderr().write_all(bytes);
}

/// `do_php_cli()`: the options that matter before startup (`-c`, `-n`,
/// `-d`, `-h`), the configuration, then [`do_cli`].
fn do_php_cli(argv: &[Vec<u8>]) -> i32 {
    // An executable that carries an application runs it, whatever its
    // arguments; `--build` writes such an executable.
    if let Some(app) = embedded::detect(argv.first().map(Vec::as_slice)) {
        return embedded::run(argv, app);
    }
    if argv.get(1).is_some_and(|a| a == b"--build") {
        return embedded::build(argv.get(2..).unwrap_or_default());
    }
    // `-S <addr>:<port> [-t docroot] [router]`: the built-in web server.
    if let Some(status) =
        php_cli_server::maybe_run(argv.get(1..).unwrap_or_default(), extensions::all)
    {
        return status;
    }
    // This thread runs the request: own php-memlimit's request heap from
    // here on, so that module startup's allocations come from it too
    // (php-memlimit's INTEGRATION.md, "Where the memory comes from"). Not
    // before `maybe_run`: the built-in server's request threads take the
    // heap per request, so its main thread must not hold it.
    php_memlimit::bind_to_current_thread();
    let argv0 = argv.first().cloned().unwrap_or_else(|| b"php".to_vec());
    let mut opts = config::Options {
        binary: std::env::current_exe().ok(),
        ..config::Options::default()
    };
    let mut define_args: Vec<Vec<u8>> = Vec::new();
    let mut g = GetOpt::new(argv, OPTIONS, true);
    while let Some((c, v)) = g.next_opt() {
        match c {
            INVALID => {
                out(&usage(&argv0));
                return 1;
            }
            _ => match u8::try_from(c).unwrap_or(0) {
                b'c' => opts.path_override = v,
                b'n' => opts.ignore = true,
                b'd' => define_args.push(v.unwrap_or_default()),
                b'h' | b'?' => {
                    out(&usage(&argv0));
                    return 0;
                }
                b'i' | b'v' | b'm' => break,
                _ => {}
            },
        }
    }
    let define_error = config::defines_syntax_error(&define_args, false);
    let applied = define_error.as_ref().map_or(define_args.len(), |(n, _)| *n);
    for arg in &define_args[..applied] {
        opts.defines.extend(php_vm::parse_cli_define(arg));
    }
    let mut cfg = Config::load(&opts);
    if let Some((_, warning)) = define_error {
        cfg.warnings.push(warning);
    }
    for w in &cfg.warnings {
        err(format!("PHP:  {w}\n").as_bytes());
    }
    if let Err(status) = startup::module_startup(&cfg) {
        return status;
    }
    if let Err(status) = preload::startup(&cfg) {
        return status;
    }
    let status = startup::final_status(do_cli(argv, &cfg));
    // A failed write to standard output set EG(exit_status) to 255
    // (sapi_cli_ub_write()), also when it happened in the final flush.
    if status == 0 && sapi::stdout_failed() {
        255
    } else {
        status
    }
}

/// `context.mode` (`php_cli.h`; the order matters).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Mode {
    Standard,
    Highlight,
    Lint,
    Strip,
    CliDirect,
    ProcessStdin,
    ReflectionFunction,
    ReflectionClass,
    ReflectionExtension,
    ReflectionZendExtension,
    ReflectionExtInfo,
    ShowIniConfig,
    ShowIniDiff,
}

const PARAM_MODE_CONFLICT: &str = "Either execute direct code, process stdin or use a file.\n";

/// The parsed request options of `do_cli()`.
#[derive(Debug, Default)]
struct Request {
    mode: Option<Mode>,
    script_file: Option<Vec<u8>>,
    exec_direct: Option<Vec<u8>>,
    exec_run: Option<Vec<u8>>,
    exec_begin: Option<Vec<u8>>,
    exec_end: Option<Vec<u8>>,
    reflection_what: Vec<u8>,
    repeats: i64,
    hide_argv: bool,
}

impl Request {
    fn mode(&self) -> Mode {
        self.mode.unwrap_or(Mode::Standard)
    }
}

/// Parses the mode options (`do_cli()`'s second `php_getopt()` loop):
/// the request, the index of the first non-option argument and the
/// parameter error, if any.
#[allow(clippy::too_many_lines)]
fn parse_request(argv: &[Vec<u8>]) -> (Request, usize, Option<&'static str>) {
    let mut r = Request {
        repeats: 1,
        ..Request::default()
    };
    let mut interactive = false;
    let mut param_error: Option<&'static str> = None;
    let mut g = GetOpt::new(argv, OPTIONS, false);
    while let Some((c, v)) = g.next_opt() {
        let v = v.unwrap_or_default();
        let mode = r.mode();
        match c {
            10 => {
                r.mode = Some(Mode::ReflectionFunction);
                r.reflection_what = v;
            }
            11 => {
                r.mode = Some(Mode::ReflectionClass);
                r.reflection_what = v;
            }
            12 => {
                r.mode = Some(Mode::ReflectionExtension);
                r.reflection_what = v;
            }
            13 => {
                r.mode = Some(Mode::ReflectionZendExtension);
                r.reflection_what = v;
            }
            14 => {
                r.mode = Some(Mode::ReflectionExtInfo);
                r.reflection_what = v;
            }
            15 => {
                if v.is_empty() {
                    r.mode = Some(Mode::ShowIniConfig);
                } else if v == b"diff" {
                    r.mode = Some(Mode::ShowIniDiff);
                } else {
                    param_error = Some("Unknown argument for --ini\n");
                }
            }
            16 => {
                r.repeats = String::from_utf8_lossy(&v).trim().parse().unwrap_or(0);
            }
            _ => match u8::try_from(c).unwrap_or(0) {
                b'a' => {
                    // Mode conflicts are checked as with a shell present;
                    // without readline the shell itself is unavailable.
                    if !interactive {
                        if mode != Mode::Standard {
                            param_error = Some(PARAM_MODE_CONFLICT);
                            continue;
                        }
                        interactive = true;
                    }
                    param_error = Some("Interactive shell (-a) requires the readline extension.\n");
                }
                b'F' => {
                    if mode == Mode::ProcessStdin {
                        if r.exec_run.is_some() || r.script_file.is_some() {
                            param_error = Some("You can use -R or -F only once.\n");
                            continue;
                        }
                    } else if mode != Mode::Standard {
                        param_error = Some(PARAM_MODE_CONFLICT);
                        continue;
                    }
                    r.mode = Some(Mode::ProcessStdin);
                    r.script_file = Some(v);
                }
                b'f' => {
                    if mode == Mode::CliDirect || mode == Mode::ProcessStdin {
                        param_error = Some(PARAM_MODE_CONFLICT);
                    } else if r.script_file.is_some() {
                        param_error = Some("You can use -f only once.\n");
                    } else {
                        r.script_file = Some(v);
                    }
                }
                b'l' if mode == Mode::Standard => r.mode = Some(Mode::Lint),
                b'r' => {
                    if mode == Mode::CliDirect {
                        if r.exec_direct.is_some() || r.script_file.is_some() {
                            param_error = Some("You can use -r only once.\n");
                            continue;
                        }
                    } else if mode != Mode::Standard || interactive {
                        param_error = Some(PARAM_MODE_CONFLICT);
                        continue;
                    }
                    r.mode = Some(Mode::CliDirect);
                    r.exec_direct = Some(v);
                }
                b'R' => {
                    if mode == Mode::ProcessStdin {
                        if r.exec_run.is_some() || r.script_file.is_some() {
                            param_error = Some("You can use -R or -F only once.\n");
                            continue;
                        }
                    } else if mode != Mode::Standard {
                        param_error = Some(PARAM_MODE_CONFLICT);
                        continue;
                    }
                    r.mode = Some(Mode::ProcessStdin);
                    r.exec_run = Some(v);
                }
                b'B' | b'E' => {
                    let begin = c == i32::from(b'B');
                    let slot_used = if begin {
                        r.exec_begin.is_some()
                    } else {
                        r.exec_end.is_some()
                    };
                    if mode == Mode::ProcessStdin {
                        if slot_used {
                            param_error = Some(if begin {
                                "You can use -B only once.\n"
                            } else {
                                "You can use -E only once.\n"
                            });
                            continue;
                        }
                    } else if mode != Mode::Standard || interactive {
                        param_error = Some(PARAM_MODE_CONFLICT);
                        continue;
                    }
                    r.mode = Some(Mode::ProcessStdin);
                    if begin {
                        r.exec_begin = Some(v);
                    } else {
                        r.exec_end = Some(v);
                    }
                }
                b's' => {
                    if mode == Mode::CliDirect || mode == Mode::ProcessStdin {
                        param_error = Some("Source highlighting only works for files.\n");
                    } else {
                        r.mode = Some(Mode::Highlight);
                    }
                }
                b'H' => r.hide_argv = true,
                b'w' => {
                    if mode == Mode::CliDirect || mode == Mode::ProcessStdin {
                        param_error = Some("Source stripping only works for files.\n");
                    } else {
                        r.mode = Some(Mode::Strip);
                    }
                }
                _ => {}
            },
        }
    }
    (r, g.optind, param_error)
}

thread_local! {
    /// The VM [`start_modules`] made, until the first request takes it
    /// ([`new_request_vm`]).
    static FIRST_VM: std::cell::RefCell<Option<Vm>> = const { std::cell::RefCell::new(None) };
}

/// The modules' part of `php_module_startup()`: php-src starts its
/// modules once, before `do_cli()` looks at its arguments, so what they
/// report at startup (an INI value a module refuses, ...) comes ahead of
/// everything a run prints: `-v`'s banner, "Could not open input file",
/// `--repeat`'s "Executing for the first time...". Here the modules start
/// with a VM, so the first request's VM is made now and kept for it.
fn start_modules(cfg: &Config) {
    let mut vm = new_vm(cfg);
    // What a module reported while starting sits in the VM's output buffer:
    // it goes out now, ahead of whatever the CLI itself prints next.
    vm.flush_stdout();
    FIRST_VM.with(|v| *v.borrow_mut() = Some(vm));
}

/// `do_cli()`, after the modules' startup; the VM made for that is let go
/// here when no request took it (`-v`, a script that cannot be opened).
fn do_cli(argv: &[Vec<u8>], cfg: &Config) -> i32 {
    start_modules(cfg);
    let status = do_cli_requests(argv, cfg);
    if let Some(vm) = FIRST_VM.with(|v| v.borrow_mut().take()) {
        // No request ran on it: nothing to shut down, and the process
        // exits next.
        vm.discard();
    }
    status
}

/// `do_cli()`.
#[allow(clippy::too_many_lines)]
fn do_cli_requests(argv: &[Vec<u8>], cfg: &Config) -> i32 {
    // First pass: -i, -v and -m end processing right away.
    let mut g = GetOpt::new(argv, OPTIONS, false);
    while let Some((c, _)) = g.next_opt() {
        match u8::try_from(c).unwrap_or(0) {
            b'i' => {
                return run_snippet(
                    cfg,
                    b"<?php phpinfo(INFO_ALL & ~INFO_CREDITS);",
                    &[],
                    false,
                    Release::Discard,
                )
                .min(0);
            }
            b'v' => {
                out(version_banner().as_bytes());
                return 0;
            }
            b'm' => {
                return run_snippet(cfg, MODULES_SNIPPET, &[], false, Release::Discard).min(0);
            }
            _ => {}
        }
    }
    let (mut req, mut optind, param_error) = parse_request(argv);
    if let Some(e) = param_error {
        out(e.as_bytes());
        return 1;
    }
    if req.hide_argv {
        proctitle::hide_args();
        // php_cli.c zeroes argv[1..] in place once the options are parsed,
        // and the code of -r/-B/-R/-E and the file of -F point into argv:
        // they run as empty code, and -F names an empty file (php8.5 -H -r
        // 'echo 1;' prints nothing; -H -F f.php fails to open "").
        for code in [
            &mut req.exec_direct,
            &mut req.exec_begin,
            &mut req.exec_run,
            &mut req.exec_end,
        ]
        .into_iter()
        .flatten()
        {
            code.clear();
        }
        if req.mode() == Mode::ProcessStdin {
            if let Some(f) = &mut req.script_file {
                f.clear();
            }
        }
    }
    let mut repeats = req.repeats;
    // "Don't repeat fork()ed processes." (`pid == getpid()` in do_cli()).
    let pid = std::process::id();
    if repeats > 1 {
        out(b"Executing for the first time...\n");
    }
    let mut exit_status = 0;
    loop {
        // Only set script_file if not set already, not in direct/stdin
        // mode and not after `--`.
        let mode = req.mode();
        if argv.len() > optind
            && req.script_file.is_none()
            && mode != Mode::CliDirect
            && mode != Mode::ProcessStdin
            && argv[optind - 1] != b"--"
        {
            req.script_file = Some(argv[optind].clone());
            optind += 1;
        }
        // Nothing runs on this thread after the last request: its VM is
        // discarded as php-src's fast shutdown does, not dropped.
        let more_lint_files = mode == Mode::Lint && argv.len() > optind && argv[optind] != b"--";
        let how = if repeats > 1 || more_lint_files {
            Release::Drop
        } else {
            Release::Discard
        };
        let status = run_request(argv, optind, &req, cfg, how);
        if mode == Mode::Lint {
            // Failures stick: the last failing status wins.
            if status != 0 {
                exit_status = status;
            }
        } else {
            exit_status = status;
        }
        if more_lint_files {
            req.script_file = None;
            continue;
        }
        repeats -= 1;
        // A child the script forked ends with its run: it used to go on
        // with the parent's remaining repeats, each printing the marker
        // and forking children of its own.
        if repeats > 0 && std::process::id() == pid {
            out(b"Finished execution, repeating...\n");
            continue;
        }
        break;
    }
    exit_status
}

const MODULES_SNIPPET: &[u8] = b"<?php
$m = get_loaded_extensions();
usort($m, 'strcasecmp');
echo \"[PHP Modules]\\n\";
foreach ($m as $e) echo $e, \"\\n\";
echo \"\\n[Zend Modules]\\n\";
$z = get_loaded_extensions(true);
sort($z);
foreach ($z as $e) echo $e, \"\\n\";
echo \"\\n\";
";

/// Creates a VM with the configuration and the CLI symbols.
fn new_vm(cfg: &Config) -> Vm {
    let opts = VmOptions {
        ini: cfg.entries.clone(),
    };
    let stdout: Box<dyn Write> =
        Box::new(std::io::BufWriter::with_capacity(1 << 16, sapi::RawStdout));
    let mut vm = extensions::with_all_extensions(|refs| Vm::with_extensions(&opts, stdout, refs));
    startup::report_module_diagnostics(cfg, &std::mem::take(&mut vm.module_diagnostics));
    vm.set_configuration(cfg.configuration.values.clone());
    vm.set_native_stack_size(usize::try_from(VM_STACK).unwrap_or(usize::MAX));
    sapi::register(&mut vm, cfg);
    vm
}

fn new_request_vm(cfg: &Config) -> Result<Vm, i32> {
    // The first request runs on the VM the modules started with.
    let mut vm = match FIRST_VM.with(|v| v.borrow_mut().take()) {
        Some(vm) => vm,
        None => new_vm(cfg),
    };
    if let Err(error) = preload::install(&mut vm) {
        let status = vm.shutdown(Err(error)).max(1);
        release(vm, Release::Discard);
        return Err(status);
    }
    Ok(vm)
}

/// How a request's VM is released once `Vm::shutdown` has run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Release {
    /// Dropped: another request follows on this thread (`--repeat`, `-l`
    /// with more files to check).
    Drop,
    /// Discarded like php-src's fast request shutdown (`Vm::discard`): the
    /// process exits next, so the internal function, class and constant
    /// tables need not be freed one entry at a time.
    Discard,
}

/// Releases `vm` after its request.
fn release(vm: Vm, how: Release) {
    match how {
        Release::Drop => {
            drop(vm);
            // The next request on this thread starts with a fresh objects
            // store and collector, as php-src's `init_executor()` gives it.
            php_vm::reset::release_dropped_vm_objects();
        }
        Release::Discard => {
            // Clean and fast process exit: ensure all output buffers and streams
            // are flushed, then perform bulk VM teardown via fast discard
            // without doing massive tree-traversal drops of the entire AST,
            // function/class hash maps, or compiler symbol tables when the OS
            // is about to reclaim the address space upon std::process::exit(status).
            // Matches C PHP `zend_destroy_modules` which doesn't individually walk
            // and free static user-space tables on process exit (using std::mem::forget).
            let _ = std::io::stdout().flush();
            let _ = std::io::stderr().flush();
            vm.discard();
        }
    }
}

/// `php_request_startup()`: output buffering, `zend_activate()`, the
/// execution timer (`max_execution_time` from `-d` or php.ini), RINIT and
/// `memory_limit` accounting.
fn request_startup(vm: &mut Vm) {
    vm.request_startup();
}

/// Runs PHP code for an informational mode (`-i`, `-m`, `--r*`); `args`
/// become `$argv[1..]`.
fn run_snippet(
    cfg: &Config,
    code: &[u8],
    args: &[Vec<u8>],
    with_handles: bool,
    how: Release,
) -> i32 {
    let _ = with_handles;
    let mut vm = match new_request_vm(cfg) {
        Ok(vm) => vm,
        Err(status) => return status,
    };
    let mut request_argv = vec![b"Standard input code".to_vec()];
    request_argv.extend_from_slice(args);
    vm.set_cli_args("Standard input code", args);
    // php_cli.c: without a script file, `path_translated` is `php_self`.
    vm.request_info = php_sapi::RequestInfo {
        path_translated: Some(b"Standard input code".to_vec()),
        argv: request_argv.clone(),
        ..php_sapi::RequestInfo::default()
    };
    sapi::register_variables(
        &mut vm,
        &sapi::Request {
            php_self: b"Standard input code",
            script_filename: b"",
            argv: &request_argv,
        },
    );
    request_startup(&mut vm);
    let r = vm.run_main(code, &ZStr::from("Command line code"));
    let status = vm.shutdown(r);
    release(vm, how);
    status
}

/// `cli_seek_file_begin()` and reading the script: a directory opens
/// (as with `fopen()`) but reads as empty.
fn open_script(file: &[u8]) -> Option<Vec<u8>> {
    let p = std::path::Path::new(std::ffi::OsStr::from_bytes(file));
    if std::fs::File::open(p).is_err() {
        could_not_open(file);
        return None;
    }
    Some(std::fs::read(p).unwrap_or_default())
}

fn could_not_open(file: &[u8]) {
    err(format!(
        "Could not open input file: {}\n",
        String::from_utf8_lossy(file)
    )
    .as_bytes());
}

/// The absolute, symlink-resolved path of the primary script
/// (`VCWD_REALPATH` in `php_cli.c`, through the realpath cache); the path
/// as given when it does not resolve.
fn real_path(file: &[u8]) -> Vec<u8> {
    php_streams::paths::realpath(file).unwrap_or_else(|| file.to_vec())
}

fn lossy(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// One request (`do_repeat:` to `out:` of `do_cli()`).
#[allow(clippy::too_many_lines)]
fn run_request(argv: &[Vec<u8>], optind: usize, req: &Request, cfg: &Config, how: Release) -> i32 {
    let mode = req.mode();
    // The script source (from the file, or stdin for file modes).
    let mut src: Option<Vec<u8>> = None;
    let php_self: Vec<u8>;
    let mut script_filename: Vec<u8> = Vec::new();
    if let Some(f) = &req.script_file {
        match open_script(f) {
            Some(s) if mode != Mode::ProcessStdin => src = Some(s),
            Some(_) => {}
            None => return 1,
        }
        php_self = f.clone();
        script_filename.clone_from(f);
    } else {
        php_self = b"Standard input code".to_vec();
        if mode < Mode::CliDirect {
            let mut s = Vec::new();
            let _ = std::io::stdin().read_to_end(&mut s);
            src = Some(s);
        }
    }
    // $argv: php_self, then the arguments after the options.
    let mut request_argv: Vec<Vec<u8>> = vec![php_self.clone()];
    request_argv.extend(argv.iter().skip(optind).cloned());

    match mode {
        Mode::Lint => {
            let src = src.unwrap_or_default();
            lint(cfg, &src, &php_self, how)
        }
        Mode::Strip | Mode::Highlight => {
            let func = if mode == Mode::Strip {
                "php_strip_whitespace"
            } else {
                "highlight_file"
            };
            let echo = if mode == Mode::Strip { "echo " } else { "" };
            let file = if req.script_file.is_some() {
                php_self.clone()
            } else {
                // Source from stdin: hand it over in a temporary file.
                let tmp = std::env::temp_dir().join(format!("php-cli-src-{}", std::process::id()));
                if std::fs::write(&tmp, src.unwrap_or_default()).is_err() {
                    return 1;
                }
                tmp.into_os_string().into_vec()
            };
            let code = format!("<?php {echo}{func}($argv[1]);").into_bytes();
            let r = run_snippet(cfg, &code, std::slice::from_ref(&file), false, how);
            if req.script_file.is_none() {
                let _ = std::fs::remove_file(std::ffi::OsStr::from_bytes(&file));
            }
            r
        }
        Mode::Standard | Mode::CliDirect | Mode::ProcessStdin => {
            let mut vm = match new_request_vm(cfg) {
                Ok(vm) => vm,
                Err(status) => return status,
            };
            vm.set_cli_args(&lossy(&php_self), &request_argv[1..]);
            // php_cli.c: the script's realpath, else `php_self`.
            vm.request_info = php_sapi::RequestInfo {
                path_translated: Some(real_path(&php_self)),
                argv: request_argv.clone(),
                ..php_sapi::RequestInfo::default()
            };
            // Under -H the script names in $_SERVER point into the zeroed
            // argv (php8.5: PHP_SELF, SCRIPT_NAME, SCRIPT_FILENAME and
            // PATH_TRANSLATED are ""); $argv is a copy and keeps them.
            let hidden = req.hide_argv && req.script_file.is_some();
            sapi::register_variables(
                &mut vm,
                &sapi::Request {
                    php_self: if hidden {
                        b"".as_slice()
                    } else {
                        php_self.as_slice()
                    },
                    script_filename: if hidden {
                        b"".as_slice()
                    } else {
                        script_filename.as_slice()
                    },
                    argv: &request_argv,
                },
            );
            let status = match mode {
                Mode::Standard => {
                    let src = src.unwrap_or_default();
                    let path = if req.script_file.is_some() {
                        real_path(&php_self)
                    } else {
                        php_self.clone()
                    };
                    execute_script(&mut vm, &src, &path)
                }
                Mode::CliDirect => {
                    request_startup(&mut vm);
                    let r = eval_code(
                        &mut vm,
                        req.exec_direct.as_deref().unwrap_or_default(),
                        "Command line code",
                    );
                    vm.shutdown(r)
                }
                _ => process_stdin(&mut vm, req),
            };
            release(vm, how);
            status
        }
        Mode::ReflectionFunction
        | Mode::ReflectionClass
        | Mode::ReflectionExtension
        | Mode::ReflectionZendExtension => {
            let what = &req.reflection_what;
            let ctor = match mode {
                Mode::ReflectionFunction if what.windows(2).any(|w| w == b"::") => {
                    "ReflectionMethod::createFromMethodName($argv[1])"
                }
                Mode::ReflectionFunction => "new ReflectionFunction($argv[1])",
                Mode::ReflectionClass => "new ReflectionClass($argv[1])",
                Mode::ReflectionExtension => "new ReflectionExtension($argv[1])",
                _ => "new ReflectionZendExtension($argv[1])",
            };
            let code = format!(
                "<?php try {{ $r = {ctor}; }} catch (Throwable $e) {{ echo 'Exception: ', $e->getMessage(), \"\\n\"; exit(1); }} echo $r, \"\\n\";"
            );
            run_snippet(cfg, code.as_bytes(), std::slice::from_ref(what), false, how)
        }
        Mode::ReflectionExtInfo => {
            if req.reflection_what == b"main" {
                let mut vm = match new_request_vm(cfg) {
                    Ok(vm) => vm,
                    Err(status) => return status,
                };
                request_startup(&mut vm);
                out(&show_main_ini(&vm.ini));
                let status = vm.shutdown(Ok(()));
                release(vm, how);
                return status;
            }
            let code = b"<?php $n = $argv[1];
if (extension_loaded($n)) { (new ReflectionExtension($n))->info(); }
else { echo \"Extension '$n' not present.\\n\"; exit(1); }";
            run_snippet(
                cfg,
                code,
                std::slice::from_ref(&req.reflection_what),
                false,
                how,
            )
        }
        Mode::ShowIniConfig => {
            out(show_ini_config(cfg).as_bytes());
            0
        }
        Mode::ShowIniDiff => {
            let mut vm = match new_request_vm(cfg) {
                Ok(vm) => vm,
                Err(status) => return status,
            };
            request_startup(&mut vm);
            out(&show_ini_diff(&vm.ini));
            let status = vm.shutdown(Ok(()));
            release(vm, how);
            status
        }
    }
}

/// `--ini`.
fn show_ini_config(cfg: &Config) -> String {
    use std::fmt::Write as _;
    let mut s = String::new();
    let _ = writeln!(
        s,
        "Configuration File (php.ini) Path: \"{}\"",
        config::CONFIG_FILE_PATH
    );
    let _ = match &cfg.opened_path {
        Some(p) => writeln!(s, "Loaded Configuration File:         \"{}\"", lossy(p)),
        None => writeln!(s, "Loaded Configuration File:         (none)"),
    };
    let _ = match &cfg.scanned_path {
        Some(p) => writeln!(s, "Scan for additional .ini files in: \"{}\"", lossy(p)),
        None => writeln!(s, "Scan for additional .ini files in: (none)"),
    };
    let _ = writeln!(
        s,
        "Additional .ini files parsed:      {}",
        cfg.scanned_files
            .as_deref()
            .map_or_else(|| "(none)".to_string(), lossy)
    );
    s
}

/// `display_ini_entries(NULL)` in the CLI's text mode. Only the core
/// definitions belong to module number zero, not extension entries
/// registered under `Core` by the VM. Values go through each entry's
/// displayer ([`php_support::ini::IniDisplayer`]).
fn show_main_ini(ini: &php_support::ini::IniRegistry) -> Vec<u8> {
    use php_support::ini::core_directives;
    let definitions = core_directives();
    let entries = ini.ini_entries_registered(Some("Core")).unwrap_or_default();
    let mut s = Vec::new();
    for e in entries {
        if !definitions
            .iter()
            .any(|d| d.module == "Core" && d.name == e.name)
        {
            continue;
        }
        if s.is_empty() {
            s.extend_from_slice(b"\nDirective => Local Value => Master Value\n");
        }
        s.extend_from_slice(e.name.as_bytes());
        let (local, master) = e.displayed(false);
        for value in [local, master] {
            s.extend_from_slice(b" => ");
            s.extend_from_slice(&value);
        }
        s.push(b'\n');
    }
    s
}

/// `--ini=diff`: compare the effective registered value to the definition,
/// not to the master value (which already includes `php.ini` and `-d`).
fn show_ini_diff(ini: &php_support::ini::IniRegistry) -> Vec<u8> {
    let mut s = b"Non-default INI settings:\n".to_vec();
    for e in ini.ini_get_all(None).unwrap_or_default() {
        if e.local_value == e.builtin_default_value {
            continue;
        }
        s.extend_from_slice(e.name.as_bytes());
        s.extend_from_slice(b": ");
        for (i, value) in [e.builtin_default_value.as_deref(), e.local_value.as_deref()]
            .into_iter()
            .enumerate()
        {
            if i != 0 {
                s.extend_from_slice(b" -> ");
            }
            if let Some(v) = value {
                s.push(b'"');
                s.extend_from_slice(v.split(|&c| c == 0).next().unwrap_or_default());
                s.push(b'"');
            } else {
                s.extend_from_slice(b"(none)");
            }
        }
        s.push(b'\n');
    }
    s
}

/// `php_resolve_path()` for `auto_prepend_file`/`auto_append_file`:
/// relative names are looked up in `include_path`, then the working
/// directory.
fn resolve_path(vm: &Vm, name: &[u8]) -> Option<Vec<u8>> {
    let is_file = |p: &[u8]| std::path::Path::new(std::ffi::OsStr::from_bytes(p)).is_file();
    if name.starts_with(b"/") || name.starts_with(b"./") || name.starts_with(b"../") {
        return is_file(name).then(|| name.to_vec());
    }
    let include_path = vm.ini_string("include_path").unwrap_or_default();
    for dir in include_path.split(|&c| c == b':').filter(|d| !d.is_empty()) {
        let mut cand = dir.to_vec();
        if !cand.ends_with(b"/") {
            cand.push(b'/');
        }
        cand.extend_from_slice(name);
        if is_file(&cand) {
            return Some(cand);
        }
    }
    is_file(name).then(|| name.to_vec())
}

/// `php_execute_script()`: `auto_prepend_file`, the primary script, then
/// `auto_append_file`, and request shutdown.
fn execute_script(vm: &mut Vm, src: &[u8], path: &[u8]) -> i32 {
    request_startup(vm);
    vm.script_timer();
    let extra = |vm: &mut Vm, directive: &str| -> Result<(), Throw> {
        let name = vm.ini_string(directive).unwrap_or_default();
        if name.is_empty() {
            return Ok(());
        }
        let Some(full) = resolve_path(vm, &name) else {
            return missing_required_file(vm, &name);
        };
        // Recorded like any `require`d file (`get_included_files()`,
        // `*_once`).
        let real = ZStr::from(real_path(&full));
        if vm.included_set.insert(real.clone()) {
            vm.included.push(real);
        }
        vm.include_file(&lossy(&full))
    };
    let mut r = extra(vm, "auto_prepend_file");
    if r.is_ok() {
        r = vm.run_main(src, &ZStr::from(path));
    }
    if r.is_ok() {
        r = extra(vm, "auto_append_file");
    }
    vm.shutdown(r)
}

/// `zend_execute_script(ZEND_REQUIRE, ...)` of an `auto_prepend_file` or
/// `auto_append_file` that cannot be opened: the plain wrapper's warning,
/// then `ZMSG_FAILED_REQUIRE_FOPEN`, whose `zend_throw_error()` is a plain
/// `E_ERROR` while no code is executing (Zend/zend.c), both reported at
/// "Unknown" line 0 (php8.5: exit status 255).
fn missing_required_file(vm: &mut Vm, name: &[u8]) -> Result<(), Throw> {
    let errno = std::fs::File::open(std::ffi::OsStr::from_bytes(name))
        .err()
        .and_then(|e| e.raw_os_error())
        .unwrap_or(libc::ENOENT);
    vm.error(
        2,
        &format!(
            "Unknown: Failed to open stream: {}",
            php_streams::sys::strerror(errno)
        ),
    )?;
    let include_path = vm.ini_string("include_path").unwrap_or_default();
    vm.error(
        1,
        &format!(
            "Failed opening required '{}' (include_path='{}')",
            lossy(name),
            lossy(&include_path)
        ),
    )?;
    Err(Throw::Fatal)
}

/// `zend_eval_string_ex(code, NULL, name, 1)`.
fn eval_code(vm: &mut Vm, code: &[u8], name: &str) -> Result<(), Throw> {
    vm.run_eval(code, &ZStr::from(name))
}

/// `PHP_CLI_MODE_PROCESS_STDIN`: `-B`, then `-R`/`-F` for every line
/// of `STDIN` (with `$argn`/`$argi`), then `-E`.
fn process_stdin(vm: &mut Vm, req: &Request) -> i32 {
    request_startup(vm);
    let mut r = Ok(());
    if let Some(b) = &req.exec_begin {
        r = eval_code(vm, b, "Command line begin code");
    }
    let stdin = vm.constants.get(b"STDIN".as_slice()).cloned();
    let script_src: Option<(Vec<u8>, Vec<u8>)> = match (&req.exec_run, &req.script_file) {
        (None, Some(f)) => Some((f.clone(), real_path(f))),
        _ => None,
    };
    let mut index: i64 = 0;
    while r.is_ok() && vm.exit_status == 0 {
        let Some(stdin) = &stdin else { break };
        let line = match vm
            .call_value(&Value::Str(ZStr::from("fgets")), vec![stdin.clone()])
            .map(Value::try_into_str)
        {
            Ok(Ok(s)) => s,
            Ok(Err(_)) => break,
            Err(t) => {
                r = Err(t);
                break;
            }
        };
        let mut l = line.as_bytes().to_vec();
        while l.last().is_some_and(|&c| c == b'\n' || c == b'\r') {
            l.pop();
        }
        index += 1;
        sapi::set_global(vm, "argn", Value::Str(ZStr::from(l)));
        sapi::set_global(vm, "argi", Value::Int(index));
        if let Some(code) = &req.exec_run {
            r = eval_code(vm, code, "Command line run code");
        } else if let Some((given, path)) = &script_src {
            if let Ok(s) = std::fs::read(std::ffi::OsStr::from_bytes(given)) {
                r = vm.run_main(&s, &ZStr::from(path.as_slice()));
            } else {
                could_not_open(given);
                vm.exit_status = 1;
            }
        }
    }
    if r.is_ok() {
        if let Some(e) = &req.exec_end {
            r = eval_code(vm, e, "Command line end code");
        }
    }
    vm.shutdown(r)
}

/// `-l`: `php_lint_script()` (the whole compile, its diagnostics reported
/// by the engine as in any request: `display_errors`, `log_errors`,
/// `html_errors`, the fatal error backtrace), the CLI's verdict line
/// through the output layer (`zend_printf`), then request shutdown.
fn lint(cfg: &Config, src: &[u8], php_self: &[u8], how: Release) -> i32 {
    let mut vm = match new_request_vm(cfg) {
        Ok(vm) => vm,
        Err(status) => return status,
    };
    request_startup(&mut vm);
    let verdict = if vm.lint_script(src, &ZStr::from(php_self)) {
        format!("No syntax errors detected in {}\n", lossy(php_self))
    } else {
        vm.exit_status = 255;
        format!("Errors parsing {}\n", lossy(php_self))
    };
    vm.echo(verdict.as_bytes());
    let status = vm.shutdown(Ok(()));
    release(vm, how);
    status
}

#[cfg(test)]
mod tests {
    use super::memcap::{address_space_cap, meminfo_kb};
    use super::*;
    #[allow(unused_imports)]
    use php_runtime::{KeyOwned, KeyRef, Kind, KindMut, Owned};

    #[test]
    fn usage_uses_program_basename() {
        let u = String::from_utf8(usage(b"/usr/bin/php8")).unwrap();
        assert!(u.starts_with("Usage: php8 [options] [-f] <file> [--] [args...]\n"));
        let u = String::from_utf8(usage(b"weird")).unwrap();
        assert!(u.starts_with("Usage: php [options]"));
        assert!(u.contains("  -C               Do not chdir"));
    }

    #[test]
    fn version_banner_format() {
        let v = version_banner();
        assert!(v.starts_with(&format!("PHP {} (cli) (built: ", php_vm::PHP_VERSION)));
        assert!(
            v.contains(") (NTS)\nCopyright \u{a9} The PHP Group and Contributors\nZend Engine v")
        );
        // zend_append_version_info(): "    with %s v%s, %s, by %s\n".
        assert!(v.ends_with(&format!(
            ", Copyright \u{a9} Zend by Perforce\n    with Zend OPcache v{}, Copyright \u{a9}, by Zend by Perforce\n",
            php_vm::PHP_VERSION
        )));
    }

    fn args(a: &[&str]) -> Vec<Vec<u8>> {
        std::iter::once("php")
            .chain(a.iter().copied())
            .map(|s| s.as_bytes().to_vec())
            .collect()
    }

    #[test]
    fn mode_conflicts() {
        let (_, _, e) = parse_request(&args(&["-r", "echo 1;", "-F", "x"]));
        assert_eq!(e, Some(PARAM_MODE_CONFLICT));
        let (_, _, e) = parse_request(&args(&["-F", "a", "-R", "b"]));
        assert_eq!(e, Some("You can use -R or -F only once.\n"));
        let (_, _, e) = parse_request(&args(&["-r", "1", "-s"]));
        assert_eq!(e, Some("Source highlighting only works for files.\n"));
        let (r, _, e) = parse_request(&args(&["-r", "echo 3;", "-l"]));
        assert_eq!(e, None);
        assert_eq!(r.mode(), Mode::CliDirect);
        let (r, ind, e) = parse_request(&args(&["-l", "a.php", "b.php"]));
        assert_eq!(e, None);
        assert_eq!(r.mode(), Mode::Lint);
        assert_eq!(ind, 2);
    }

    #[test]
    fn builtin_date_shape() {
        assert_eq!(BUILD_DATE.len(), 20);
    }

    #[test]
    fn address_space_cap_follows_memory_and_swap() {
        const GIB: u64 = 1 << 30;
        let meminfo: &[u8] = b"MemTotal:       32597444 kB\nMemFree:        25000000 kB\n\
            SwapTotal:       8388604 kB\nSwapFree:        8388604 kB\n";
        let total: u64 = (32_597_444 + 8_388_604) * 1024;
        assert_eq!(address_space_cap(None, Some(meminfo)), total / 4 * 3);
        assert!(address_space_cap(None, Some(meminfo)) > 29 * GIB);
        // A small machine keeps the 4 GiB floor.
        let small: &[u8] = b"MemTotal:        2000000 kB\nSwapTotal:             0 kB\n";
        assert_eq!(address_space_cap(None, Some(small)), 4 * GIB);
        // No, or malformed, meminfo: the floor.
        assert_eq!(address_space_cap(None, None), 4 * GIB);
        assert_eq!(
            address_space_cap(None, Some(b"garbage\nMemTotal: lots\n")),
            4 * GIB
        );
        // The environment override is taken verbatim, even below the floor.
        assert_eq!(address_space_cap(Some(512), Some(meminfo)), 512 << 20);
        assert_eq!(address_space_cap(Some(16384), None), 16 * GIB);
    }

    #[test]
    fn meminfo_fields_parse_in_kb() {
        let m: &[u8] = b"MemTotal:       32597444 kB\nSwapTotal:       8388604 kB\n";
        assert_eq!(meminfo_kb(m, b"MemTotal:"), 32_597_444);
        assert_eq!(meminfo_kb(m, b"SwapTotal:"), 8_388_604);
        assert_eq!(meminfo_kb(m, b"SwapFree:"), 0);
        assert_eq!(meminfo_kb(b"", b"MemTotal:"), 0);
        assert_eq!(meminfo_kb(b"MemTotal: x kB\n", b"MemTotal:"), 0);
    }

    fn ini_registry(entries: &[(&str, &str)]) -> php_support::ini::IniRegistry {
        let mut config = php_support::ini::CLI_OVERRIDES.to_vec();
        config.extend_from_slice(entries);
        let mut diagnostics = Vec::new();
        php_support::ini::IniRegistry::with_core(config, &mut diagnostics)
    }

    #[test]
    fn main_ini_core_entries_and_displayers() {
        use php_support::ini::{Access, IniDirective, ModifyHandler};
        let mut ini = ini_registry(&[
            ("display_errors", "stderr"),
            ("precision", "17"),
            ("docref_root", ""),
        ]);
        let mut diagnostics = Vec::new();
        ini.register(
            IniDirective::new(
                "date.timezone",
                Some("UTC"),
                Access::ALL,
                ModifyHandler::None,
                "Core",
            ),
            &mut diagnostics,
        );
        let s = String::from_utf8(show_main_ini(&ini)).unwrap();
        // zend_uv.html_errors is 1 whatever html_errors says (php8.5 -n --ri main).
        assert!(s.starts_with(
            "\nDirective => Local Value => Master Value\nhighlight.comment => <span style=\"color: #FF8000\">#FF8000</span> => <span style=\"color: #FF8000\">#FF8000</span>\n"
        ));
        assert!(s.contains("display_errors => STDERR => STDERR\n"));
        assert!(s.contains("html_errors => Off => Off\n"));
        assert!(s.contains("implicit_flush => On => On\n"));
        assert!(s.contains("docref_root => no value => no value\n"));
        assert!(s.contains("output_handler => no value => no value\n"));
        assert!(s.contains("precision => 17 => 17\n"));
        assert!(!s.contains("date.timezone"));
        assert!(!s.contains("default_socket_timeout"));
    }

    #[test]
    fn main_ini_color_displayer_prints_spans() {
        let ini = ini_registry(&[("html_errors", "1"), ("highlight.comment", "")]);
        let s = String::from_utf8(show_main_ini(&ini)).unwrap();
        assert!(s.contains(
            "highlight.comment => <span style=\"color: \"></span> => <span style=\"color: \"></span>\n"
        ));
        assert!(s.contains(
            "highlight.default => <span style=\"color: #0000BB\">#0000BB</span> => <span style=\"color: #0000BB\">#0000BB</span>\n"
        ));
        assert!(s.contains("html_errors => On => On\n"));
    }

    #[test]
    fn main_ini_display_errors_modes() {
        for (value, shown) in [
            ("0", "Off"),
            ("off", "Off"),
            ("yes", "STDOUT"),
            ("stdout", "STDOUT"),
            ("STDERR", "STDERR"),
            ("2suffix", "STDERR"),
            ("256", "Off"),
            ("3", "STDOUT"),
            ("258", "STDERR"),
            ("-254", "STDERR"),
            (" \t+2suffix", "STDERR"),
            ("2e3", "STDERR"),
            ("999999999999999999999999", "STDOUT"),
            ("-999999999999999999999999", "Off"),
        ] {
            let ini = ini_registry(&[("display_errors", value)]);
            let s = String::from_utf8(show_main_ini(&ini)).unwrap();
            assert!(s.contains(&format!("display_errors => {shown} => {shown}\n")));
        }
        let shown =
            |v: Option<&[u8]>| php_support::ini::IniDisplayer::DisplayErrors.display(v, false);
        assert_eq!(shown(None), b"STDOUT");
        assert_eq!(shown(Some(b"")), b"Off");
        assert_eq!(shown(Some(b"stderr\0tail")), b"Off");
    }

    #[test]
    fn main_ini_display_errors_distinguishes_local_and_master() {
        let mut ini = ini_registry(&[("display_errors", "stderr")]);
        let mut diagnostics = Vec::new();
        ini.ini_set("display_errors", b"off", &mut diagnostics);
        let s = String::from_utf8(show_main_ini(&ini)).unwrap();
        assert!(s.contains("display_errors => Off => STDERR\n"));
        ini.ini_set("display_errors", b"stdout", &mut diagnostics);
        let s = String::from_utf8(show_main_ini(&ini)).unwrap();
        assert!(s.contains("display_errors => STDOUT => STDERR\n"));
    }

    #[test]
    fn main_ini_generic_displayer_preserves_embedded_nul() {
        let mut ini = ini_registry(&[("docref_root", "master")]);
        let mut diagnostics = Vec::new();
        ini.ini_set("docref_root", b"local\0\xfftail", &mut diagnostics);
        let s = show_main_ini(&ini);
        let row = b"docref_root => local\0\xfftail => master\n";
        assert!(s.windows(row.len()).any(|w| w == row));
        ini.ini_set("docref_root", b"\0hidden", &mut diagnostics);
        let s = show_main_ini(&ini);
        let row = b"docref_root => no value => master\n";
        assert!(s.windows(row.len()).any(|w| w == row));
    }

    #[test]
    fn ini_diff_uses_builtin_defaults_and_effective_values() {
        let mut ini = ini_registry(&[
            ("precision", "17"),
            ("docref_root", ""),
            ("auto_prepend_file", ""),
        ]);
        let mut diagnostics = Vec::new();
        ini.ini_set("precision", b"18", &mut diagnostics);
        let s = String::from_utf8(show_ini_diff(&ini)).unwrap();
        assert!(s.starts_with("Non-default INI settings:\n"));
        assert!(s.contains("html_errors: \"1\" -> \"0\"\n"));
        assert!(s.contains("implicit_flush: \"0\" -> \"1\"\n"));
        assert!(s.contains("max_execution_time: \"30\" -> \"0\"\n"));
        assert!(s.contains("precision: \"14\" -> \"18\"\n"));
        assert!(s.contains("auto_prepend_file: (none) -> \"\"\n"));
        assert!(!s.contains("docref_root:"));
        assert!(!s.contains("error_reporting:"));
        assert!(!s.contains("serialize_precision:"));
    }

    #[test]
    fn ini_diff_preserves_null_empty_and_case_insensitive_order() {
        use php_support::ini::{Access, IniDirective, IniRegistry, ModifyHandler};
        let mut ini = IniRegistry::new();
        let mut diagnostics = Vec::new();
        for (name, default) in [
            ("z.test", Some("")),
            ("A.test", None),
            ("b.test", Some("old")),
        ] {
            ini.register(
                IniDirective::new(name, default, Access::ALL, ModifyHandler::None, "test"),
                &mut diagnostics,
            );
        }
        ini.ini_set("z.test", b"", &mut diagnostics);
        ini.ini_set("A.test", b"", &mut diagnostics);
        ini.ini_set("b.test", b"\xff\"\n\0hidden", &mut diagnostics);
        assert_eq!(
            show_ini_diff(&ini),
            b"Non-default INI settings:\nA.test: (none) -> \"\"\nb.test: \"old\" -> \"\xff\"\n\"\n"
        );
    }

    #[test]
    fn ini_diff_omits_rejected_startup_value() {
        let ini = ini_registry(&[("precision", "-2")]);
        let s = String::from_utf8(show_ini_diff(&ini)).unwrap();
        assert!(!s.contains("precision:"));
    }

    #[test]
    fn new_vm_preserves_complete_configuration() {
        let path =
            std::env::temp_dir().join(format!("php-cli-get-cfg-var-{}.ini", std::process::id()));
        std::fs::write(
            &path,
            "items[2]=first\nitems[]=second\n[PATH=/app]\nprecision=8\n",
        )
        .unwrap();
        let cfg = Config::load(&config::Options {
            path_override: Some(path.as_os_str().as_bytes().to_vec()),
            ignore: true,
            defines: vec![("precision".into(), "11".into())],
            ..config::Options::default()
        });
        let mut vm = new_vm(&cfg);
        let value = vm
            .call_function("get_cfg_var", vec![Value::from("items")])
            .unwrap();
        assert!(matches!(value.kind(), Kind::Array(_)));
        let value = vm
            .call_function("get_cfg_var", vec![Value::from("/app")])
            .unwrap();
        assert!(matches!(value.kind(), Kind::Array(_)));
        let value = vm
            .call_function("get_cfg_var", vec![Value::from("precision")])
            .unwrap();
        assert!(matches!(value.kind(), Kind::Str(value) if value.as_bytes() == b"11"));
        assert_eq!(vm.ini_long("precision"), 11);
        let _ = std::fs::remove_file(path);
    }
}
