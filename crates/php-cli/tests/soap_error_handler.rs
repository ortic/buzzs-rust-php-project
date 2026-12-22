// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! `use_soap_error_handler(true)` while no SOAP method runs
//! (`soap_real_error_handler()` in ext/soap/soap.c): a fatal error becomes a
//! fault response with the buffered output as its detail, and nothing is
//! displayed.

use std::io::Write;
use std::process::{Command, Stdio};

fn run(source: &str) -> String {
    let mut child = Command::new(env!("CARGO_BIN_EXE_php"))
        .args(["-n", "-d", "log_errors=0", "-d", "display_errors=1"])
        .args(["-d", "fatal_error_backtraces=0", "-d", "memory_limit=16M"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start the CLI");
    child
        .stdin
        .take()
        .expect("CLI stdin")
        .write_all(source.as_bytes())
        .expect("write the script");
    let out = child.wait_with_output().expect("run the script");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn envelope(message: &str, detail: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<SOAP-ENV:Envelope \
         xmlns:SOAP-ENV=\"http://schemas.xmlsoap.org/soap/envelope/\"><SOAP-ENV:Body>\
         <SOAP-ENV:Fault><faultcode>SOAP-ENV:Server</faultcode><faultstring>{message}\
         </faultstring>{detail}</SOAP-ENV:Fault></SOAP-ENV:Body></SOAP-ENV:Envelope>\n"
    )
}

#[test]
fn fatal_errors_become_fault_responses() {
    let start = "<?php use_soap_error_handler(true); error_reporting(0); ob_start(); echo 'a<b'; ";
    let detail = "<detail>a&lt;b</detail>";
    // Whatever `error_reporting` is: the handler does not look at it.
    assert_eq!(
        run(&format!("{start} trigger_error('user & error', E_USER_ERROR);")),
        envelope("user &amp; error", detail)
    );
    assert_eq!(
        run(&format!("{start} eval('final abstract class A {{}}');")),
        envelope(
            "Cannot use the final modifier on an abstract class",
            detail
        )
    );
    // The memory limit: the buffer is read before it is discarded.
    let out = run(&format!("{start} str_repeat('x', 99999999);"));
    assert!(out.contains("<faultstring>Allowed memory size of 16777216 bytes exhausted"));
    assert!(out.contains(detail), "{out}");
    let out = run(&format!("{start} throw new Exception('boom');"));
    assert!(out.contains("<faultstring>Uncaught Exception: boom in "), "{out}");
}

#[test]
fn other_errors_are_not_displayed_while_it_is_on() {
    let out = run("<?php use_soap_error_handler(true); echo $a, 'x'; echo error_get_last()['message'], ini_get('display_errors'), \"\\n\"; use_soap_error_handler(false); echo $b;");
    assert_eq!(
        out,
        "xUndefined variable $a1\n\nWarning: Undefined variable $b in Standard input code on line 1\n"
    );
}
