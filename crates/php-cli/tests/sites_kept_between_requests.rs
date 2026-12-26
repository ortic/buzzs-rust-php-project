// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! What property and method sites found is kept from request to request
//! (`php_vm`'s `kept_cache`) where it holds in all of them, and never
//! answers for another class or scope: the same compiled functions meet,
//! request by request, a class of the same name declared under a condition
//! or by `eval` with another layout, with `__get`/`__call` coming and
//! going, a class of a file compiled again (`opcache_invalidate`), a
//! trait's method in two classes, a parent's code run for two subclasses,
//! one file's code and one closure in the scopes of several classes,
//! readonly and `private(set)` properties, dynamic properties at other
//! positions, builtin methods and user ones at one site, and more classes
//! that are gone after the request than are held on to. And classes that
//! a loader finds in files of their own, which are handed out from an
//! earlier request without running the file (`Vm::hand_out_kept`): some
//! never change, some do, and some requests declare another class of the
//! name, a parent's or an interface's too, before the loader is asked.
//! And sites that name a class (`new Name`, `Name::m()`) or a keyword
//! (`self::`, `parent::`, `static::`), whose name is another class, an
//! alias or nothing in the next request (`Class::declared_in`).
//! And requests that end with hundreds of objects alive, held in every
//! way there is (`object::empty_objects`): the next one starts afresh.
//! Expected: `/usr/bin/php8.5 -n -d memory_limit=1G -S` with the same
//! options, the same requests in the same order.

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

/// The requests `main.php?v=..` of the folder `fixture`, `versions` in turn,
/// answer as its `expected.out` says.
fn requests_answer_as_in_php(fixture: &str, versions: &[u32], env: (&str, &str)) {
    let src = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join(fixture);
    let (var, value) = env;
    let dir = format!("{fixture}-{}-{var}-{value}", std::process::id());
    let dir = std::env::temp_dir().join(dir);
    std::fs::create_dir_all(&dir).expect("make a folder");
    for entry in std::fs::read_dir(&src).expect("the fixture").flatten() {
        std::fs::copy(entry.path(), dir.join(entry.file_name())).expect("copy");
    }
    let mut child = Command::new(env!("CARGO_BIN_EXE_php"))
        .args(["-n", "-d", "memory_limit=1G"])
        .args(["-d", "opcache.enable_cli=1", "-d", "opcache.enable=1"])
        .args(["-d", "opcache.file_update_protection=0"])
        .args(["-d", "html_errors=0", "-d", "display_errors=1"])
        .args(["-S", "127.0.0.1:0", "-t"])
        .arg(&dir)
        .env(var, value)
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
    let folder = dir.to_str().expect("UTF-8");
    let expected = std::fs::read_to_string(src.join("expected.out")).expect("the answers");
    let mut expected = expected.split_inclusive('\n').peekable();
    for (i, v) in versions.iter().enumerate() {
        let n = i + 1;
        let title = format!("== request {n}: v={v}\n");
        assert_eq!(expected.next(), Some(title.as_str()));
        let mut want = String::new();
        while let Some(line) = expected.next_if(|l| !l.starts_with("== request ")) {
            want.push_str(line);
        }
        assert_eq!(
            get(port, &format!("/main.php?v={v}&n={n}")).replace(folder, "%DIR%"),
            want,
            "{title}{var}={value}"
        );
    }
    assert_eq!(expected.next(), None);
}

const WAYS: [(&str, &str); 3] = [
    ("BUZZS_JIT", "1"),
    ("BUZZS_JIT", "0"),
    ("BUZZS_JIT_TEMPLATES", "always"),
];

#[test]
fn kept_sites_answer_for_the_request_s_classes_and_scopes() {
    for env in WAYS {
        requests_answer_as_in_php("kept_sites", &[1, 1, 2, 3, 3, 1, 2, 2, 3, 1, 1], env);
    }
}

#[test]
fn kept_sites_answer_for_classes_handed_out_to_a_loader() {
    let versions = [1, 1, 1, 2, 2, 3, 3, 1, 4, 4, 1, 2, 3, 1, 1];
    for env in WAYS {
        requests_answer_as_in_php("kept_loaded", &versions, env);
    }
}

#[test]
fn objects_alive_at_the_end_go_with_their_request() {
    for env in WAYS {
        requests_answer_as_in_php("kept_objects", &[1, 2, 1, 1], env);
    }
}

#[test]
fn kept_sites_ask_again_what_a_class_name_stands_for() {
    let versions = [1, 1, 2, 2, 3, 3, 4, 1, 5, 5, 2, 5, 4, 5, 1, 3, 1, 1];
    for env in WAYS {
        requests_answer_as_in_php("kept_named", &versions, env);
    }
}
