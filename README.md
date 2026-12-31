# FerricPHP

**FerricPHP** (formerly `buzzs-rust-php-project`) is an independent, from-scratch re-implementation of PHP 8.5+ in Rust whose goal is 100% `php-src` `.phpt` conformance and runtime performance matching or beating the classic C implementation.

- **Conformance:** **22,536 / 22,536** in-scope `php-src` `.phpt` tests passing (**100.0% pass rate**, **0 failures**, **0 warnings**, **0 baseline entries**), with 11 former C/C++ libraries replaced by Rust engines — latest full-run archive in [28-DEC-2026.full-test-run.log](28-DEC-2026.full-test-run.log) (earlier logs archived under `logs/`).
- **Script speed (no JIT):** **0.894× C PHP 8.5** total wall time (**0.893×** CPU time; **10.6% faster than C**) across the `perf/bench/timing.py` suite using a pure C-layout bytecode interpreter with zero JIT (`lto = "fat"`, `codegen-units = 1`, `strip = "symbols"`).
- **Real applications (25 WordPress & MediaWiki pages):** **0.972× C** first request (**1.17×** vs C without JIT) and **1.082× C** cached repeat (**1.027×** avg) against C PHP 8.5 with JIT enabled (`apps/wordpress/home` at **0.32× / 0.84× C**, `apps/mediawiki/main-page` at **0.78× / 1.08× C**).
- **WebAssembly:** compiles to `site/wasm/ferricphp.wasm` powering live client-side WordPress, MediaWiki, `phpinfo()`, and a PHP Playground in `site/try.html`.

| Benchmark suite (28 Dec 2026, `fat` LTO release) | C PHP 8.5 (`/usr/bin/php8.5`) | FerricPHP (release, no JIT) | Ratio |
| --- | --- | --- | --- |
| Scripts wall-clock (`perf/bench/timing.py`) | 13.56 s | 12.12 s | **0.894×** |
| Scripts CPU (user + system) | 13.48 s | 12.04 s | **0.893×** |
| 25 WP + MW pages, 1st request (C JIT on / off) | 2,136 ms / 1,823 ms | 2,075 ms / 2,141 ms | **0.972× / 1.17×** |
| 25 WP + MW pages, repeat request (C JIT on) | 1,202 ms | 1,301 ms | **1.082×** |

The original PHP is written in C. This project ports it to idiomatic, best-practice Rust
(clippy-pedantic clean, `unsafe` only in audited FFI modules), matching PHP's observable
behaviour byte for byte: error messages, line numbers, `var_dump` layout, float printing.

Current implementation coverage, test results, and remaining work are tracked in
[FEATURE_GAP.md](FEATURE_GAP.md).

## Layout

A Cargo workspace; one crate per concern (engine) or per PHP extension (libraries). The full
list with the php-src files each one ports is in [CLAUDE.md](CLAUDE.md). The important ones:

| Crate | Role |
|---|---|
| `php-lexer`, `php-parser` | tokenizer and PHP 8.x parser/AST |
| `php-runtime` | zval, zend_string, ordered hash table, operators, type juggling, var_dump/serialize |
| `php-vm`, `php-cli` | compiler, executor, classes, exceptions, generators, fibers; the `php` binary |
| `phpt-runner` | Rust port of `run-tests.php`; runs `.phpt` files and reports pass rates |
| `php-*` (the rest) | one library per extension, each with its own oracle-driven test suite |

## Installing

With Docker there is nothing to install. This serves the PHP application in the current directory
at http://localhost:8080 (`-t public` at the end for a document root below it):

```sh
docker run --rm -p 8080:8080 -v "$PWD:/app" ghcr.io/ferricphp/ferricphp
```

To build it yourself: [INSTALL.md](INSTALL.md) lists everything a build needs, and what some tasks need on top:
rustup, which installs the project's pinned nightly Rust by itself, and one `apt install` line
for the system libraries that the extension crates link.

## Building and running

```sh
cargo build -p php-cli -p php-shims -p phpt-runner # builds target/debug/{php,php-cgi,php-fpm,php-server,phpt-runner}
target/debug/php -r 'echo 1+2, "\n";'           # 3
target/debug/php script.php
```

`target/debug/php-server` is a web server with PHP inside, in place of nginx and php-fpm, with
static files, HTTP/2, TLS, a worker mode and WebSockets: see
[high-performance-server.md](high-performance-server.md), and try `target/debug/php-server -t site_demo_ws`.

Run the php-src suite (or any subdirectory of it) against our binary:

```sh
env -u LANGUAGE target/debug/phpt-runner --php target/debug/php -j 8 -q --no-artifacts --summary-depth 2 modules/php-src/tests
target/debug/phpt-runner --php target/debug/php -j 8 -q --no-artifacts modules/php-src/Zend/tests
```

`env -u LANGUAGE` matters only if your shell exports `LANGUAGE` (glibc's gettext lets it override
`LC_ALL`, which fails six ext/gettext tests under any PHP, including `/usr/bin/php8.5`). Drop `-q` to list every test; add `--show-diff` to see expected-vs-actual for failures.
`--json report.json` plus `scripts/update_feature_gap.py report.json` rewrites the `%` column
of FEATURE_GAP.md from a run. `phpt-baseline.txt` lists known failures so CI only fails on
regressions (`--baseline phpt-baseline.txt`, refresh with `--update-baseline`).

Per-crate checks, as required before any work is declared done:

```sh
cargo fmt && cargo clippy --all-targets -p <crate> && cargo test -p <crate>
```

The full run, recorded as evidence in git, is one command:

```sh
./run-all-tests.sh               # add --no-commit to write the log without committing it
```

It builds the whole workspace in release mode, runs `cargo test --workspace --release`, the
full in-scope PHPT suite on the release `php` (every PASS/FAIL line, a diff for each failure,
checked against `phpt-baseline.txt`) and `perf/bench/timing.py` against `/usr/bin/php8.5`. All of
the output goes to `<DD-MON-YYYY>.full-test-run.log` in the repository root, ending in a summary
of the four phases, and the script commits that file locally (it never pushes).
The latest is `28-DEC-2026.full-test-run.log` (older historical runs live in `logs/`).

Use incremental dev-profile builds (`cargo build`) or `--profile release-fast` (thin LTO, 50 codegen units) for correctness checks and scoped PHPT runs. Reserve `--release` for production builds and performance measurements: `[profile.release]` uses `lto = "fat"`, `codegen-units = 1`, and `strip = "symbols"`, which produces the fastest and smallest binary (~101 MB) at the cost of a longer final link.
Keep build directories consistent and avoid `cargo clean` during edit/test loops.
For multiple affected crates, combine their `-p` selectors in one command.

## Single-file applications

`php --build` writes one executable that carries an application and runs it:

```sh
php --build app/ -o myapp            # a directory, started at index.php (--entry <file> for another)
php --build tool.phar -o tool        # an existing phar (native format), started at its stub
php --build script.php -o script     # one script
./myapp --any --arguments            # every argument goes to the application as $argv
```

The output is a copy of the `php` executable (or of `--runtime <php>`) with the
application appended as a phar archive; started, it runs that archive and reads no
php.ini. Inside, files have `phar://` paths, with the limits a phar has
(`realpath()` and `chdir()` into the application do not work; data the application
writes belongs outside it). `crates/php-cli/src/embedded.rs` has the format.

For an executable that needs nothing installed where it runs (no PHP, no shared
libraries), build from a statically linked runtime:

```sh
scripts/build-static.sh              # target/static/x86_64-unknown-linux-gnu/release/php
target/static/x86_64-unknown-linux-gnu/release/php --build app/ -o myapp
```

`STATIC_PGO=1 scripts/build-static.sh` makes the static runtime profile-guided, with
the training `scripts/pgo-build.sh` uses (measured against the plain static build:
start-up -18%, `perf/bench/suite` page_render -12%, objects -14%, arrays -14%,
`Zend/bench.php` -3%); `STATIC_TRAIN=<command>` adds a run of your own application
(`$PGO_PHP` is the instrumented php) to the training. An embedded archive's
signature is checked when the executable is built, not at every start:
`composer --version` takes 87 M instructions as a single-file application, 260 M as
`php composer`.

The static build links the system's static archives (`lib*.a`), so it holds the
extensions whose libraries have one on Ubuntu: 41 of the 53, among them openssl,
pdo_sqlite, pcre, mbstring, zlib, bz2, intl, sodium, gmp, fileinfo and mysqli. Left
out for now: the libxml family (dom, simplexml, xml, xmlreader, xmlwriter, soap, xsl:
no static libxslt), zip (no static libzip), curl and gd (not tried: large dependency
trees), iconv and gettext (glibc loads their data from the host). Extensions are Cargo
features of `php-cli` (`ext-*`); `STATIC_FEATURES` chooses them. What still comes from
the host at run time: `/etc/resolv.conf` and friends for DNS, and CA certificates for
TLS (fileinfo's libmagic database is built into the binary).

## Performance

The deliverable is one number: run the C implementation and this one side by side on
identical inputs, each with its default configuration, and the total runtime of ours must be
at most 1.10x the total runtime of C. C's CLI default has opcache loaded but disabled
(`opcache.enable_cli=0`) and no JIT; ours has no JIT.

```sh
python3 perf/bench/timing.py     # builds the release php if needed, then compares it with /usr/bin/php8.5
```

`perf/bench/timing.py` builds the release `php` of the checkout (`cargo build --release -p php-cli`,
so `target/release/php`, the binary `scripts/acceptance.sh` measures too; give a binary as the
argument to measure that one instead), then runs Zend/bench.php, Zend/micro_bench.php, `perf/bench/suite/*.php`
and the `perf/bench/<op>.php` loops, plus a generated loop for each PHP function a first probe
finds slower than C (so the set varies between runs), under both binaries, alternately on the
same cores, takes the fastest of 3 rounds per input and compares the totals. **Met** (release build of
`e61829e3b` against PHP 8.5.13, 20 Dec 2026, PHASE 4 of `20-DEC-2026.full-test-run.log`): ours
15.65 s against C's 15.66 s, **0.999x** wall-clock (1.000x CPU time) over 281 inputs, 222 of
them within 1.10x.

`scripts/acceptance.sh` is the per-workload guide: it builds the release binary
(non-PIE and BOLT-laid-out by default, see below; `ACCEPTANCE_BUILD=plain` for a quick one) and counts the
user-space instructions of 83 workloads against the counts recorded for C in
`perf/bench/goal.tsv` (each may cost at most 1.10x), recorded from `/usr/bin/php8.5`
(PHP 8.5.12) on 22 Nov 2026 (`suite:page_render` on 3 Dec). It has not been run on the
current interpreter (C's ops, no JIT). `perf/README.md` explains the instruction-count method.

### Profile-guided build

The standard release build is `scripts/nopie-build.sh`, what `scripts/acceptance.sh` builds by
default: `php` non-PIE (`-C relocation-model=static`, at the cost of ASLR for the executable's
own image; shared libraries and the Apache module keep it), then laid out by LLVM BOLT
(`scripts/bolt-build.sh`, when `apt install bolt-21` has installed it) from a run of the
benchmarks, of Doctrine DBAL (`scripts/train/app.sh`; fetch it once with
`app-tests/run-all-app-tests.sh --fetch-only doctrine-dbal`, without it that part is left out),
of a small site and a file with every operation on every kind of operand, both written for this,
and of php-src's tests that expect no message (`scripts/train/serve.py`; the tests count little:
they say what can run, not how often). mysqli and PDO's MySQL driver are only trained with a
server to talk to, given in `MYSQL_TEST_HOST`, `MYSQL_TEST_USER`, `MYSQL_TEST_PASSWD` and
`MYSQL_TEST_DB`; without one the build says so and goes on. The code requests run is packed
together, which saves few instructions but instruction-cache misses. Measured on 26 Dec 2026 on warm Laravel pages, which nothing is
trained on, in CPU time a round (C PHP: 15.86 ms): plain build 35.9 ms, non-PIE 34.7, with BOLT
trained on the benchmarks alone 34.5, on the benchmarks and DBAL 31.05. Non-PIE is there because
BOLT cannot rewrite the PIE build. The profile-guided build below is opt-in: trained on the
benchmarks and php-src tests, without DBAL, it speeds up what it was trained on (Zend/bench.php
-7.5% CPU) but made WordPress +3.7% simulated cycles (+4.4% instructions), with or without BOLT.
WordPress and MediaWiki are measurement benchmarks, never training targets.

`scripts/pgo-build.sh` builds the release binaries twice. The first build is instrumented and
runs the benchmarks above, eight php-src test folders (Zend, tests, ext/standard, spl, pcre,
json, date, mbstring) and Doctrine DBAL when it is there; the second build is compiled with the
record of how that code ran, so the compiler lays out and inlines the interpreter for the paths
PHP code takes. The source is the same and so is the behaviour: the whole in-scope php-src suite gives
the same results on these binaries as on the plain build.

```sh
rustup component add llvm-tools     # once: the compiler's llvm-profdata
scripts/pgo-build.sh                # target/release/php, profile-guided, PIE
PGO_NOPIE=1 scripts/pgo-build.sh    # target/nopie/<host>/release/php: profile-guided, non-PIE
                                    # (+ BOLT layout when llvm-bolt is installed; PGO_BOLT=0: without)
```

`PGO_TRAIN=<command>` adds a training step of your own, run with `PGO_PHP`, `PGO_PHP_CGI` and
`PGO_PHP_FPM` set to the instrumented binaries: serving the pages of the application the build
is for is the best training there is.

Measured on 27 Nov 2026 (Rust 1.100.0, `4d54095d`) on one page of a large framework
application, in user-space instructions per request: 1,043.4 M with the plain release build,
951.2 M with the repository's training alone (8.8% fewer), 911.7 M with that application's
pages added through `PGO_TRAIN` (12.6% fewer). CPU cycles, which are what the visitor waits
for, fell by about a sixth in both cases. A later plain `cargo build --release` builds without
the profile again.

## Reference source

`modules/php-src/` is a READ-ONLY copy of https://github.com/php/php-src — the specification
this port is written against, and the source of the `.phpt` tests. Only the test directories
are kept (`tests/`, `Zend/tests/`, `ext/**/tests/`, `sapi/**/tests/`, and the one `.phpt` that
sits beside its extension's sources, `ext/**/*.phpt`: 24,382 `.phpt` files, against 237 MB for
a full clone), and it is gitignored. Fetch it with

```sh
scripts/fetch-phpt-tests.sh
```

The tests are under the PHP License 3.01. The script pins the revision the conformance numbers
are measured against — `f94e9ce7460` (php-src master of 18 Dec 2026) — because
`phpt-baseline.txt` and the pass rate are only meaningful for one php-src revision;
`scripts/fetch-phpt-tests.sh --verify` checks an existing checkout against that pin. Moving to
a newer php-src means editing the pin and re-baselining.

`/usr/bin/php8.5` (PHP 8.5.13) is used as an oracle by the library test suites. Where 8.5 and php-src master differ, the port follows master.

## License

buzzs-rust-php-project is a Rust port of [php-src](https://github.com/php/php-src), and most
of its files are derivative works of php-src C files. The copyright is shared:

```
Copyright © 2025–2026, David Buzz <davidbuzz@gmail.com>
Copyright © 1999–2026, The PHP Group and Contributors.
Copyright © 1999–2026, Zend Technologies Ltd., a subsidiary company of Perforce Software, Inc.
```

The individual authors named in each ported C file's header also hold copyright in the
Rust port of that file. The repository is distributed under the BSD-3-Clause, the license
php-src master uses. See [LICENSE](LICENSE).

Some crates are derived from libraries that php-src bundles under other licenses, and those
parts stay under them. libmbfl (`php-mbstring`) and libbcmath (`php-bcmath`) are
**LGPL-2.1**. timelib (`php-date`) is MIT, lexbor is Apache-2.0, and there are others.
[THIRD_PARTY.md](THIRD_PARTY.md) lists every component, its copyright holders and the
crates derived from it. The license texts are in [LICENSES/](LICENSES/). The test tree
under `modules/php-src`, `tools/lcov` (GPL-2.0-or-later) and the linked system libraries
keep their own licenses.

If you want to reuse files from this repository, the [LICENSE](LICENSE) file has a
plain-language addendum listing what compliance requires:

- keep every copyright notice, the port's and the upstream ones;
- ship LICENSE, THIRD_PARTY.md and LICENSES/;
- don't use the project's or the authors' names to endorse your product;
- follow the upstream license for any third-party portion.

## Related work

Projects with a related thesis or implementation:

- **[francescotinti/php-rust](https://github.com/francescotinti/php-rust)** /
  [phprust.com](https://phprust.com/) — a Rust PHP implementation targeting PHP 8.5,
  using the mago parser and a HIR-to-bytecode pipeline. Its methodology is very
  different from ours: it does not pass the `.phpt` test suite and does not target
  performance or completeness, so the two projects could not interoperate.
- **[jolicode/rphp](https://github.com/jolicode/rphp)** — AI-assisted experiment
  ([write-up](https://jolicode.com/blog/writing-the-php-virtual-machine-in-rust-with-a-lot-of-help-from-ai))
  exploring a Rust PHP VM and copy-on-write request forking.
- Earlier/smaller efforts: `rust-php/php`, `tagua-vm` (archived), various experimental
  interpreters and parsers (`wudi/php-parser`, `jorgsowa/rust-php-parser`);
  [mago](https://github.com/carthage-software/mago) is a PHP toolchain (not an engine)
  in Rust.

This project follows php-src `master`, organizes extensions as per-extension crates,
and uses `.phpt` tests and per-workload instruction counts as its compatibility and
performance measures.

## Community

**Rewrite It In Rust** is a Discord server for people re-implementing software in Rust —
cleanroom rewrites, AI-assisted coding and crate makers. This project's work fits it well,
and its Disboard listing carries the invite:
[disboard.org/server/1563548271614627963][discord].

[discord]: https://disboard.org/server/1563548271614627963

## Resource notes

Many agents build concurrently on one machine, so `.cargo/config.toml` caps `cargo` at 6
jobs, every oracle `php` invocation passes `-d memory_limit=1G`, and the `php` binary caps its
own address space (at the larger of 4 GiB and 75% of RAM plus swap; `FERRICPHP_MAX_AS_MB`
overrides it). See the "Resource limits" section of CLAUDE.md.
