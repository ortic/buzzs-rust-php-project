#!/usr/bin/env python3
# buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
# SPDX-License-Identifier: BSD-3-Clause
"""The broad part of the training of scripts/bolt-build.sh: PHP as programs use it.

usage: serve.py PHP [site] [tests]        PHP: the instrumented binary

site   the program of our own in scripts/train/site (and what scripts/train/operands.php
       writes: every operation on every kind of operand), served by `php -S` and by php-fpm.
tests  php-src's own tests of the folders below, each requested twice of a `php -S`: once
       compiled, once from the cache. Left out are tests that expect a message (error,
       warning, exception): what goes wrong is not what a program does all day; and those that
       need settings, input or processes of their own. A folder in which more than a quarter
       of the tests that can be compared answer something else (no database, a file missing)
       trained its error paths: its counts are thrown away.

Neither is chosen by what some application needs, and no application the project measures
(WordPress, MediaWiki, Laravel) is in it: owner's rule, TODO.md.

Env:   TRAIN_ROUNDS=<n>  rounds over the pages of the site for each server (default 12)
       TRAIN_JOBS=<n>    test folders served at the same time (default 3)
       TRAIN_SECONDS=<n> the time each test folder may take (default 60; the MySQL ones take it)
       TRAIN_FOLDERS=<..>  test folders, instead of the list in this file
       BOLT_TESTS=<file> the process ids of the servers of `tests` are added to it, for
                         scripts/bolt-op-pairs.py; `failed` behind it: not to be counted
       MYSQL_TEST_HOST, _USER, _PASSWD, _DB  a server for the mysqli and PDO parts; without
                         them, or when it does not answer, a line says that these are left out
Logs:  target/train/     Exit: 0 trained, 1 a server did not start or no page was right.
"""
import collections
import concurrent.futures
import glob
import http.client
import json
import os
import re
import shutil
import signal
import socket
import struct
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.realpath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
WORK = os.path.join(ROOT, "target", "train")
SOURCE = os.path.join(ROOT, "modules", "php-src")
FOLDERS = ["Zend/tests", "tests/classes", "tests/lang", "tests/basic", "tests/output", "ext/standard/tests",
           "ext/spl/tests", "ext/pcre/tests", "ext/mbstring/tests", "ext/json/tests", "ext/date/tests",
           "ext/session/tests", "ext/ctype/tests", "ext/filter/tests", "ext/hash/tests", "ext/random/tests",
           "ext/reflection/tests", "ext/tokenizer/tests", "ext/dom/tests", "ext/simplexml/tests",
           "ext/xml/tests", "ext/pdo_sqlite/tests"]
MYSQL = ["ext/mysqli/tests", "ext/pdo_mysql/tests"]
BESIDE = ["ext/pdo/tests", "tests/probe_cache.inc"]  # files the tests above include
MESSAGE = re.compile(rb"(Fatal|Parse|Compile|Recoverable fatal) error|Warning|Notice|Deprecated|Error\b|Exception")
ALONE = re.compile(rb"pcntl_|posix_kill|proc_open|popen|exec\(|system\(|passthru|sleep\(|set_time_limit|max_execution_time|memory_limit"
                   rb"|STDIN|STDOUT|STDERR|php://std|\$argv|PHP_BINARY|TEST_PHP|socket_server|fsockopen|gethostby|dns_|opcache_|ignore_user_abort")
SECTIONS = {b"TEST", b"FILE", b"EXPECT", b"EXPECTF", b"EXPECTREGEX", b"CREDITS", b"SKIPIF", b"CLEAN", b"EXTENSIONS",
            b"DESCRIPTION", b"CONFLICTS", b"GET", b"WHITESPACE_SENSITIVE", b"FLAKY"}
CACHE = ["-d", "opcache.enable=1", "-d", "opcache.enable_cli=1", "-d", "opcache.file_update_protection=0"]
PLAIN = ["-d", "display_errors=1", "-d", "log_errors=0", "-d", "html_errors=0", "-d", "error_reporting=-1", "-d", "precision=14",
         "-d", "zend.assertions=1", "-d", "max_execution_time=5", "-d", "date.timezone=UTC"]


class Builtin:
    """`php -S` on a free port."""

    def __init__(self, php, root, options, log, env=None):
        self.log = open(log, "wb")
        self.process = subprocess.Popen([php, "-n", *options, "-S", "127.0.0.1:0", "-t", root], stdin=subprocess.DEVNULL,
                                        stdout=self.log, stderr=subprocess.STDOUT, env={**os.environ, **(env or {})}, cwd=root)
        self.port = None
        for _ in range(600):
            with open(log, "rb") as f:
                m = re.search(rb"\(http://127\.0\.0\.1:(\d+)\) started", f.read())
            if m:
                self.port = int(m[1])
                return
            if self.process.poll() is not None:
                break
            time.sleep(0.1)
        raise SystemExit(f"train/serve: the server did not start, see {log}")

    def request(self, method, url, headers=None, body=None, timeout=60):
        c = http.client.HTTPConnection("127.0.0.1", self.port, timeout=timeout)
        try:
            c.request(method, url, body, headers or {})
            r = c.getresponse()
            return r.status, r.getheaders(), r.read()
        finally:
            c.close()

    def stop(self):
        # SIGINT, and wait: the profile is written on the way out.
        self.process.send_signal(signal.SIGINT)
        try:
            self.process.wait(120)
        except subprocess.TimeoutExpired:
            self.process.kill()
            print("train/serve: a server had to be killed: what it ran is not counted", file=sys.stderr)
        self.log.close()


class Fpm:
    """php-fpm with one worker behind a socket, asked in FastCGI. The worker ends by itself after
    `requests` (told to quit, an idle one is killed before it writes its profile)."""

    def __init__(self, php, script, work, options, requests):
        self.socket, self.script, self.left = os.path.join(work, "fpm.sock"), script, requests
        conf = os.path.join(work, "fpm.conf")
        with open(conf, "w") as f:
            f.write(f"[global]\nerror_log = {work}/fpm.log\ndaemonize = no\n[www]\nlisten = {self.socket}\npm = static\n"
                    f"pm.max_children = 1\npm.max_requests = {requests}\ncatch_workers_output = yes\nclear_env = no\n")
        self.process = subprocess.Popen([php, "-n", *options, "-F", "-y", conf], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                                        stderr=subprocess.DEVNULL, env={**os.environ, "PHP_MULTICALL_MODE": "php-fpm"})
        for _ in range(600):
            if os.path.exists(self.socket) or self.process.poll() is not None:
                break
            time.sleep(0.1)
        if not os.path.exists(self.socket):
            raise SystemExit(f"train/serve: php-fpm did not start, see {work}/fpm.log")

    @staticmethod
    def record(kind, data):
        return b"".join(struct.pack("!BBHHBB", 1, kind, 1, len(part), 0, 0) + part
                        for part in ([data[i:i + 65535] for i in range(0, len(data), 65535)] or [b""]))

    def request(self, method, url, headers=None, body=None, timeout=60):
        self.left -= 1
        path, _, query = url.partition("?")
        body = (body or "").encode()
        names = {"SCRIPT_FILENAME": self.script, "SCRIPT_NAME": "/index.php", "REQUEST_METHOD": method, "REQUEST_URI": url, "QUERY_STRING": query,
                 "DOCUMENT_URI": path, "DOCUMENT_ROOT": os.path.dirname(self.script), "SERVER_PROTOCOL": "HTTP/1.1", "GATEWAY_INTERFACE": "CGI/1.1",
                 "REMOTE_ADDR": "127.0.0.1", "REMOTE_PORT": "1", "SERVER_ADDR": "127.0.0.1", "SERVER_PORT": "80", "SERVER_NAME": "localhost",
                 "SERVER_SOFTWARE": "train", "CONTENT_LENGTH": str(len(body)) if body else ""}
        for name, value in (headers or {}).items():
            names["CONTENT_TYPE" if name == "Content-Type" else "HTTP_" + name.upper().replace("-", "_")] = value
        pairs = b""
        for name, value in names.items():
            for text in (name, value):
                pairs += bytes([len(text)]) if len(text) < 128 else struct.pack("!I", len(text) | 1 << 31)
            pairs += name.encode() + value.encode()
        with socket.socket(socket.AF_UNIX) as s:
            s.settimeout(timeout)
            s.connect(self.socket)
            s.sendall(self.record(1, struct.pack("!HB5x", 1, 0)) + self.record(4, pairs) + self.record(4, b"") +
                      (self.record(5, body) if body else b"") + self.record(5, b""))
            data = b""
            while part := s.recv(65536):
                data += part
        out, at = b"", 0
        while at + 8 <= len(data):
            _, kind, _, length, padding, _ = struct.unpack("!BBHHBB", data[at:at + 8])
            if kind == 6:
                out += data[at + 8:at + 8 + length]
            at += 8 + length + padding
        head, _, text = out.partition(b"\r\n\r\n")
        found = [tuple(x.strip() for x in line.split(":", 1)) for line in head.decode("latin1").split("\r\n") if ":" in line]
        return int(dict(found).get("Status", "200")[:3]), found, text

    def stop(self):
        while self.left > 0:
            self.request(*PAGES[self.left % len(PAGES)])
        time.sleep(3)  # (the worker writes its profile)
        self.process.send_signal(signal.SIGQUIT)
        try:
            self.process.wait(120)
        except subprocess.TimeoutExpired:
            self.process.kill()
            print("train/serve: php-fpm had to be killed: what it ran is not counted", file=sys.stderr)


FORM = {"Content-Type": "application/x-www-form-urlencoded"}
PAGES = [("GET", url, {}, None) for url in (
    "/", "/?items=1", "/articles", "/articles?page=2&sort=title", "/articles?page=3&sort=author", "/articles?sort=words&tag=river",
    "/report", "/report?by=year", "/api/articles", "/api/numbers", "/api/echo?a=1&b=2&list[]=3&list[]=4", "/api/thing/12",
    "/text", "/files", "/language?rounds=2", "/calls", "/data", "/contact", "/old/articles", "/nothing")] + [
    ("GET", "/articles", {"Accept": "application/json"}, None),
    ("GET", "/articles?page=2", {"Accept-Encoding": "gzip"}, None),
    ("POST", "/contact", FORM, "name=A&email=x&topic=2&text=short"),
    ("POST", "/contact", FORM, "name=Ada+Morgan&email=ada%40example.org&topic=2&text=A+longer+text%2C+with+words"),
    ("POST", "/api/echo", {"Content-Type": "application/json"}, '{"a": 1, "b": {"c": [1, 2, "x"]}}')]
STATUS = {"/old/articles": 301, "/nothing": 404}


def without_mysql(kind, data):
    """Says when the page over the databases had no MySQL server: a program that uses one then
    runs code of ours that lies where the linker put it, and nothing else would tell."""
    if "mysqli" in data and "mysql" in data:
        return
    names = [n for n in ("HOST", "USER", "PASSWD", "DB") if not os.environ.get("MYSQL_TEST_" + n)]
    why = ", ".join("MYSQL_TEST_" + n for n in names) + " not set" if names else data.get("failed", "no answer")
    print(f"train/serve: the site by {kind}: NO MYSQL SERVER ({why}): mysqli and PDO's MySQL driver are not trained")


def site(php):
    work = os.path.join(WORK, "site")
    shutil.rmtree(work, ignore_errors=True)
    os.makedirs(work)
    os.environ["TRAIN_WORK"] = work
    with open(os.path.join(work, "operands.php"), "wb") as f:
        subprocess.run([php, "-n", os.path.join(HERE, "operands.php")], stdout=f, check=True)
    rounds = int(os.environ.get("TRAIN_ROUNDS", 12))
    index = os.path.join(HERE, "site", "index.php")
    right = True
    options = ["-d", "memory_limit=1G", "-d", "log_errors=1", "-d", "error_log=" + os.path.join(work, "error.log"), "-d", "date.timezone=UTC", *CACHE]
    for kind in ("php -S", "php-fpm"):
        server = Fpm(php, index, work, options, 40 * rounds) if kind == "php-fpm" else Builtin(php, os.path.join(HERE, "site"), options, os.path.join(work, "serve.log"))
        cookies, codes, wrong = {}, collections.Counter(), set()
        for i in range(rounds):
            pages = list(PAGES)
            if i:
                pages += [("GET", "/" + slug, {}, None) for slug in articles[i % 5::5][:4]]
            if i < 3:
                pages.append(("GET", "/operands", {}, None))
            for method, url, headers, body in pages:
                headers = {**headers, "User-Agent": "train/1.0", "Accept-Language": "en, de;q=0.5"}
                if cookies:
                    headers["Cookie"] = "; ".join(f"{k}={v}" for k, v in cookies.items())
                status, got, text = server.request(method, url, headers, body)
                codes[status] += 1
                if status != STATUS.get(url, status if status in (200, 302, 422) else 0):
                    wrong.add(f"{method} {url} {status}")
                for name, value in got:
                    if name.lower() == "set-cookie":
                        k, _, v = value.partition(";")[0].partition("=")
                        cookies[k] = v
                if url == "/data" and not i and status == 200:
                    without_mysql(kind, json.loads(text))
                if url == "/articles" and not i:
                    articles = sorted(set(re.findall(r'href="/(articles/[a-z0-9-]+)"', text.decode("utf-8", "replace")))) or [""]
        server.stop()
        right &= not wrong
        print(f"train/serve: the site by {kind}: " + ", ".join(f"{n} of {k}" for k, n in sorted(codes.items())) +
              (f"; wrong: {', '.join(sorted(wrong)[:5])} (target/train/site/error.log)" if wrong else ""))
    return right


def read_test(path):
    with open(path, "rb") as f:
        parts = re.split(rb"^--([A-Z_]+)--[ \t]*\r?\n", f.read(), flags=re.M)
    sections = dict(zip(parts[1::2], parts[2::2]))
    expected = sections.get(b"EXPECT") or sections.get(b"EXPECTF") or sections.get(b"EXPECTREGEX") or b""
    code = sections.get(b"FILE", b"")
    if not code or set(sections) - SECTIONS or MESSAGE.search(expected) or ALONE.search(code):
        return None
    return sections


def folder(php, name):
    """The tests of one folder, in a copy of it, by a server of their own."""
    root = os.path.join(WORK, "tests")
    tests = []
    for at, _, files in os.walk(os.path.join(root, name)):
        for file in sorted(files):
            if file.endswith(".phpt") and (sections := read_test(os.path.join(at, file))):
                stem = os.path.join(at, file[:-5])
                for part, suffix in ((b"FILE", ".php"), (b"SKIPIF", ".skip.php"), (b"CLEAN", ".clean.php")):
                    if part in sections:
                        with open(stem + suffix, "wb") as f:
                            f.write(sections[part])
                tests.append((os.path.relpath(stem, root), sections))
    tests.sort()
    log = os.path.join(WORK, "tests-" + name.replace("/", "-") + ".log")
    my = {k: os.environ.get("MYSQL_TEST_" + k, "") for k in ("HOST", "USER", "PASSWD", "DB")}
    dsn = f"mysql:host={my['HOST']};dbname={my['DB']}"
    env = {"PDO_MYSQL_TEST_DSN": dsn, "PDO_MYSQL_TEST_USER": my["USER"], "PDO_MYSQL_TEST_PASS": my["PASSWD"], "TEST_PHP_SRCDIR": root}
    # (What the folder's common.phpt says: ext/pdo's helper looks for that file by PHP_SELF, a URL here.)
    env |= {"PDOTEST_DSN": "sqlite::memory:"} if "sqlite" in name else {"PDOTEST_DSN": dsn, "PDOTEST_USER": my["USER"], "PDOTEST_PASS": my["PASSWD"]}
    options = ["-d", "memory_limit=256M", *PLAIN, *CACHE, "-d", "session.save_path=" + WORK]
    count, slow = collections.Counter(), []
    server, pids = Builtin(php, root, options, log, env), []
    until = time.monotonic() + float(os.environ.get("TRAIN_SECONDS", 60))
    for stem, sections in tests:
        if time.monotonic() > until:
            count["left out"] += 1
            continue
        url = "/" + stem
        query = b"?" + sections[b"GET"].strip() if b"GET" in sections else b""
        began = time.monotonic()
        try:
            if b"SKIPIF" in sections and server.request("GET", url + ".skip.php", timeout=30)[2].lstrip()[:4].lower() == b"skip":
                count["skipped"] += 1
                continue
            for again in range(2):
                if again and time.monotonic() - began > 1:
                    break
                text = server.request("GET", url + ".php" + query.decode("latin1"), timeout=30)[2]
                if b"CLEAN" in sections:
                    server.request("GET", url + ".clean.php", timeout=30)
            count["run"] += 1
            if b"EXPECT" in sections:
                count["comparable"] += 1
                count["right"] += text.strip() == sections[b"EXPECT"].strip()
        except (OSError, http.client.HTTPException, UnicodeError, ValueError) as e:
            count["failed"] += 1
            with open(log + ".failed", "a") as f:
                print(stem, type(e).__name__, e, file=f)
            time.sleep(0.2)
            if server.process.poll() is not None or isinstance(e, TimeoutError):
                server.stop()
                pids.append(server.process.pid)
                server = Builtin(php, root, options, log, env)
        slow.append((round(time.monotonic() - began, 2), stem))
    count["seconds"] = round(sum(t for t, _ in slow), 1)
    if slow:
        with open(log, "ab") as f:
            f.write(f"slowest: {sorted(slow)[:-9:-1]}\n".encode())
    server.stop()
    pids.append(server.process.pid)
    failed = count["right"] * 4 < count["comparable"] * 3
    if failed:
        print(f"train/serve: {name}: only {count['right']} of {count['comparable']} tests as expected: not counted ({log})", file=sys.stderr)
    return name, count, pids, failed


def tests(php):
    root = os.path.join(WORK, "tests")
    shutil.rmtree(root, ignore_errors=True)
    for old in glob.glob(os.path.join(WORK, "tests*.log*")):
        os.remove(old)
    wanted = os.environ.get("TRAIN_FOLDERS", "").split() or FOLDERS + (MYSQL if os.environ.get("MYSQL_TEST_HOST") else [])
    folders = [f for f in wanted if os.path.isdir(os.path.join(SOURCE, f))]
    if not folders:
        print("train/serve: no php-src tests (scripts/fetch-phpt-tests.sh): training without them")
        return True
    for name in folders + BESIDE:
        source, copy = os.path.join(SOURCE, name), os.path.join(root, name)
        if os.path.isdir(source):
            try:
                shutil.copytree(source, copy, symlinks=True)
            except shutil.Error:
                pass  # (A test run beside this one makes files there and takes them away.)
        elif os.path.isfile(source):
            os.makedirs(os.path.dirname(copy), exist_ok=True)
            shutil.copy(source, copy)
    total = collections.Counter()
    with concurrent.futures.ThreadPoolExecutor(int(os.environ.get("TRAIN_JOBS", 3))) as pool:
        for name, count, pids, failed in pool.map(lambda name: folder(php, name), folders):
            total += count
            if os.environ.get("BOLT_TESTS"):
                with open(os.environ["BOLT_TESTS"], "a") as f:
                    f.writelines(f"{pid} failed\n" if failed else f"{pid}\n" for pid in pids)
            with open(os.path.join(WORK, "tests.log"), "a") as f:
                print(name, dict(count), file=f)
    shutil.rmtree(root, ignore_errors=True)
    print(f"train/serve: php-src's tests: {total['run']} served twice, {total['skipped']} skipped, {total['failed']} without an answer, {total['left out']} left out for the time; "
          f"{total['right']} of {total['comparable']} that can be compared as expected (target/train/tests.log)")
    return total["run"] > 0


def main():
    if len(sys.argv) < 2 or not os.access(sys.argv[1], os.X_OK) or set(sys.argv[2:]) - {"site", "tests"}:
        print(__doc__.split("\n\n")[1], file=sys.stderr)
        return 2
    php, what = os.path.realpath(sys.argv[1]), sys.argv[2:] or ["site", "tests"]
    os.makedirs(WORK, exist_ok=True)
    good = True
    if "site" in what:
        good &= site(php)
    if "tests" in what:
        good &= tests(php)
    return 0 if good else 1


sys.exit(main())
