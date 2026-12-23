// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Linked classes kept from one request to the next: a link that autoloaded
//! what its signatures name is kept, and asks for those classes again, in
//! C's order, before it is reused; enums and anonymous classes are kept
//! too; what a request left in them is gone in the next one.
//! Expected: `/usr/bin/php8.5 -S` with the same options, the same requests;
//! the classes that need each other (`cycle`) crash 8.5.12's second request,
//! so those are compared with our own first one.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

struct Server(Child, std::path::PathBuf);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
        let _ = std::fs::remove_dir_all(&self.1);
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
    let body = text.split_once("\r\n\r\n").map_or("", |(_, b)| b);
    body.to_owned()
}

#[test]
fn links_that_autoload_are_kept_and_ask_again() {
    let from = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/kept_links");
    let dir = std::env::temp_dir().join(format!("kept-links-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("make a folder");
    for f in std::fs::read_dir(&from).expect("the folder") {
        let f = f.expect("an entry");
        std::fs::copy(f.path(), dir.join(f.file_name())).expect("copy");
    }
    let mut child = Command::new(env!("CARGO_BIN_EXE_php"))
        .args(["-n", "-d", "opcache.enable_cli=1", "-d", "opcache.enable=1"])
        .args(["-d", "opcache.file_update_protection=0"])
        .args(["-d", "opcache.revalidate_freq=0"])
        .args(["-d", "html_errors=0", "-d", "display_errors=1"])
        .args(["-S", "127.0.0.1:0", "-t"])
        .arg(&dir)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run the server");
    // The server picks the port and names it: one picked here could be
    // another test's by the time the server binds it.
    let mut lines = BufReader::new(child.stderr.take().expect("stderr")).lines();
    let _server = Server(child, dir.clone());
    let banner = lines.next().expect("a banner").expect("UTF-8");
    let port: u16 = banner
        .rsplit(':')
        .next()
        .and_then(|s| s.strip_suffix(") started"))
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| panic!("bad banner {banner}"));
    // What the server says goes to the test's output, for a failure's sake.
    std::thread::spawn(move || lines.map_while(Result::ok).for_each(|l| eprintln!("{l}")));
    let page = |q: &str| get(port, &format!("/index.php{q}"));
    let mut out = String::new();
    for q in [
        "",
        "",
        "",
        "?first=Mode",
        "?first=SubResult",
        "?first=Unit",
        "?first=Base",
        "?first=square",
        "?first=Wide",
        "",
    ] {
        out.push_str(&format!("== {q}\n{}", page(q)));
    }
    let expected = std::fs::read_to_string(from.join("expected.out")).expect("read");
    assert_eq!(out, expected);
    // Classes that need each other.
    let object = |p: &str| {
        let i = p.find("object(Leaf)").unwrap_or_else(|| panic!("{p}"));
        p[i..].contains("[\"n\"]=>\n  int(1)")
    };
    for q in ["", "&first=Tree", "&first=Leaf", "&first=Tree", ""] {
        assert!(object(&page(&format!("?cycle=1{q}"))));
    }
    // A signature that no longer fits is found by the next request: the
    // classes a kept link relied on are other ones.
    std::thread::sleep(Duration::from_millis(1100));
    std::fs::write(
        dir.join("SubResult.php"),
        "<?php\nclass SubResult { public function __construct(public readonly Mode $mode) {} }\n",
    )
    .expect("write");
    for _ in 0..2 {
        let p = page("");
        assert!(
            p.contains(
                "must be compatible with Shape::join(Other|Unit $o, mode $m = Mode::Fast): ?Result"
            ),
            "{p}"
        );
    }
}
