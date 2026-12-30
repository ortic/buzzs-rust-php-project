// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! What is written to a static property, and how: every operation on a
//! property of every type, however it is named and whatever else holds its
//! value (`matrix.php`, a sample of its 36,992 combinations: `matrix.php 0 1`
//! runs all); whose property it is and who may write it (`sharing.php`); and
//! one request after another (`requests.php`). `static_properties/NAME.out` is the output of PHP master.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

fn folder() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/static_properties")
}

fn as_php(name: &str, args: &[&str], expected: &str) {
    for (opcache, jit) in [("0", "0"), ("1", "1")] {
        let out = Command::new(env!("CARGO_BIN_EXE_php"))
            .env("BUZZS_JIT", jit)
            .args(["-n", "-d", "memory_limit=1G", "-d"])
            .arg(format!("opcache.enable_cli={opcache}"))
            .args(["-d", "opcache.file_update_protection=0"])
            .arg(folder().join(name))
            .args(args)
            .output()
            .expect("run the script");
        let stdout = String::from_utf8_lossy(&out.stdout);
        for (n, (ours, theirs)) in stdout.lines().zip(expected.lines()).enumerate() {
            assert_eq!(ours, theirs, "{name}, line {}, opcache {opcache}", n + 1);
        }
        assert_eq!(stdout, expected, "{name}, opcache {opcache}");
    }
}

#[test]
fn operations_on_every_type() {
    as_php(
        "matrix.php",
        &["7", "41"],
        include_str!("static_properties/matrix.out"),
    );
}

#[test]
fn whose_property_it_is() {
    as_php(
        "sharing.php",
        &[],
        include_str!("static_properties/sharing.out"),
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
        .map_or_else(String::new, |(_, body)| body.to_owned())
}

/// Twenty requests to one server, the class linked by the first and kept.
#[test]
fn the_next_request_starts_from_the_defaults() {
    for opcache in ["0", "1"] {
        let mut child = Command::new(env!("CARGO_BIN_EXE_php"))
            .args(["-n", "-d"])
            .arg(format!("opcache.enable_cli={opcache}"))
            .args(["-d", "opcache.file_update_protection=0"])
            .args(["-S", "127.0.0.1:0", "-t"])
            .arg(folder())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start the server");
        let mut log = BufReader::new(child.stderr.take().expect("its log"));
        let server = Server(child);
        let mut line = String::new();
        let port = loop {
            line.clear();
            assert_ne!(log.read_line(&mut line).expect("read"), 0, "no server");
            if let Some((_, rest)) = line.split_once("http://127.0.0.1:") {
                let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
                break digits.parse().expect("a port");
            }
        };
        std::thread::spawn(move || std::io::copy(&mut log, &mut std::io::sink()));
        let out: String = (0..20)
            .map(|n| get(port, &format!("/requests.php?n={n}")))
            .collect();
        drop(server);
        let expected = include_str!("static_properties/requests.out");
        for (ours, theirs) in out.lines().zip(expected.lines()) {
            assert_eq!(ours, theirs, "opcache {opcache}");
        }
        assert_eq!(out, expected, "opcache {opcache}");
    }
}
