#!/bin/bash
# buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
# SPDX-License-Identifier: BSD-3-Clause
#
# The standard release build: `php` (the multicall binary that is also php-cgi, php-fpm
# and php-server) and the php-shims beside it as non-PIE executables
# (`-C relocation-model=static`), then laid out by LLVM BOLT (scripts/bolt-build.sh,
# trained on the benchmarks and on Doctrine DBAL) when llvm-bolt is installed. DBAL is
# fetched once: `app-tests/run-all-app-tests.sh --fetch-only doctrine-dbal`; without it
# the training is the benchmarks alone, and most of the gain is missing.
#
# Why non-PIE: BOLT does not rewrite the PIE build correctly (thread-local relocations);
# by itself it saves little.
# Why BOLT: the code requests run is packed together, so far fewer instruction fetches
# miss the caches. Measured 26 Dec 2026, CPU time of a round of warm Laravel pages (not
# trained on): plain build 35.9 ms, non-PIE 34.7, with BOLT trained on the benchmarks
# alone 34.5, on the benchmarks and DBAL 31.05 (scripts/bolt-build.sh has the details).
# A profile-guided build (scripts/pgo-build.sh) trained on the benchmarks and php-src
# tests, without DBAL, made WordPress slower (19 Dec 2026: +3.7% simulated cycles, +4.4%
# instructions) and is opt-in.
# Cost: the executable's image is not randomised (no ASLR for it).
#
# `--target` keeps RUSTFLAGS off build scripts and proc-macros, which must stay
# position-independent; php-sapi-apache2 (a shared module) is not built here.
#
# Usage: scripts/nopie-build.sh [cargo build options, e.g. --profile profiling]
# Env:   NOPIE_BOLT=0|1  the BOLT step (default: 1 when llvm-bolt is installed; asked for
#                        with 1, a failed rewrite fails the build, otherwise the binary is
#                        kept as built). The build before the rewrite is kept as php.nobolt.
# Output: $CARGO_TARGET_DIR (default target/nopie)/x86_64-unknown-linux-gnu/<profile>/php
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
host=$(rustc -vV | sed -n 's/^host: //p')
case "$host" in
    x86_64-*-linux-gnu) ;;
    *) echo "nopie-build: measured on x86_64 Linux only (host $host)" >&2; exit 2 ;;
esac
cd "$root"
bolt=${NOPIE_BOLT-auto}
if [ "$bolt" = auto ]; then
    if [ -n "${BOLT:-}" ] || command -v llvm-bolt-21 >/dev/null || command -v llvm-bolt >/dev/null; then
        bolt=auto
    else
        echo "nopie-build: no llvm-bolt: building without the BOLT step (apt install bolt-21; NOPIE_BOLT=0 silences this)" >&2
        bolt=0
    fi
fi
relocs=""
# The relocations kept in the executable, for the rewrite (no code changes).
[ "$bolt" = 0 ] || relocs=" -C link-arg=-Wl,--emit-relocs"
dir=${CARGO_TARGET_DIR:-$root/target/nopie}
# Without unwinding (NOPIE_PANIC=unwind keeps it): a panic, always a bug of ours, ends the
# process as a segmentation fault ends C's. The code that would clean up on the way out is
# gone and calls bind the compiler less: warm Laravel 21.51 -> 20.93 and 21.93 -> 21.33 ms.
RUSTFLAGS="${RUSTFLAGS:-} -C relocation-model=static$relocs" CARGO_TARGET_DIR="$dir" \
    CARGO_PROFILE_RELEASE_PANIC=${NOPIE_PANIC:-abort} \
    cargo build --release -p php-cli --target "$host" "$@"
RUSTFLAGS="-C relocation-model=static" CARGO_TARGET_DIR="$dir" \
    cargo build --release -p php-shims --target "$host" "$@"
[ "$bolt" != 0 ] || exit 0
# The profile directory of the build (`--profile NAME` puts it in <host>/NAME).
prof=release
for a in "$@"; do case $a in --profile=*) prof=${a#--profile=} ;; esac; done
prev=""
for a in "$@"; do [ "$prev" = --profile ] && prof=$a; prev=$a; done
out=$dir/$host/$prof
mv "$out/php" "$out/php.nobolt"
if ! scripts/bolt-build.sh "$out/php.nobolt" "$out/php"; then
    mv "$out/php.nobolt" "$out/php"
    [ "$bolt" = auto ] || exit 2
    echo "nopie-build: BOLT failed: php kept as built (bolt-build's messages above)" >&2
fi
