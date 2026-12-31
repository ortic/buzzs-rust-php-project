#!/bin/bash
# buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
# Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
#
# Post-link layout optimisation of one built executable with LLVM BOLT: the code a
# workload runs is packed together (functions ordered by who calls whom, the common path
# of each function in a straight line, rarely run parts moved away), so far fewer
# instruction fetches miss the processor's caches. The instructions executed stay the
# same: instruction counts (perf/bench/acceptance.py) do not show the gain; CPU time and
# perf/bench/cycles.sh do.
#
# Measured 26 Dec 2026 on warm Laravel pages (five pages through `php -S`, not trained on),
# CPU time of the server a round, C PHP 15.86 ms:
#   plain release build                                             35.9 ms
#   non-PIE                                                         34.7 ms
#   non-PIE, BOLT trained on the benchmarks alone                   34.5 ms
#   non-PIE, BOLT trained on the benchmarks and an application      31.05 ms (-10%)
#   (moving the program's code to huge pages at start, as C's opcache.huge_code_pages does,
#   brought nothing on the laid-out builds in two of three measurements: not done)
# The benchmarks are tight loops: they say nothing about the flat code an application
# runs, so the default training has one, Doctrine DBAL (scripts/train/app.sh), and what
# PHP programs do in general: a program written for it, which uses every operation on every
# kind of operand, and php-src's own tests (scripts/train/serve.py).
#
#   1. an instrumented copy of the executable (counts every branch itself: no `perf`,
#      no hardware counters needed)
#   2. training: BOLT_TRAIN (default: Zend/bench.php, Zend/micro_bench.php,
#      perf/bench/suite, scripts/train/app.sh, which needs Doctrine DBAL:
#      `app-tests/run-all-app-tests.sh --fetch-only doctrine-dbal`, and left out without
#      it, and scripts/train/serve.py) runs with BOLT_BIN set to that copy, in the
#      repository's root; every process of it writes its own counts when it ends, and the
#      counts are added up (bolt-op-pairs.py --weigh says how)
#   3. the executable rewritten from the profile
#
# Usage: [BOLT_TRAIN='<command using $BOLT_BIN>'] scripts/bolt-build.sh IN OUT
#   e.g. scripts/bolt-build.sh target/nopie/<host>/release/php.nobolt target/nopie/<host>/release/php
# Never train on WordPress or MediaWiki: they are measurement benchmarks, not training
# targets (owner's rule of 18 Dec 2026, TODO.md). Nor on Laravel, measured on above.
# IN must be a non-PIE build linked with its relocations kept (-Wl,--emit-relocs), as
# scripts/nopie-build.sh and `PGO_NOPIE=1 scripts/pgo-build.sh` make it (both run this
# script themselves when llvm-bolt is installed). A PIE
# build does not survive the rewrite (BOLT 21 fails to analyze its thread-local
# relocations: a segmentation fault when the first thread starts).
# A server in BOLT_TRAIN must end through its own exit path (SIGINT or SIGTERM, not
# SIGKILL): the profile is written then.
# Env:   BOLT=<llvm-bolt>   the tool (default llvm-bolt-21, then llvm-bolt; apt: bolt-21)
#        MYSQL_TEST_HOST, MYSQL_TEST_USER, MYSQL_TEST_PASSWD, MYSQL_TEST_DB
#                           a MySQL or MariaDB server for the training; without one the build
#                           goes on, says so, and mysqli and PDO's MySQL driver stay where the
#                           linker put them
#        BOLT_KEEP=1        keep the instrumented copy and the profile (beside OUT)
#        BOLT_SYMBOLS=1     keep the symbol table in OUT (for perf and the like); without it
#                           OUT is stripped, as the release profile strips a plain build
# Exit:  0 built, 2 setup or tool error.
set -u
[ $# -eq 2 ] || { sed -n '/^# Usage:/,/^#   e.g./p' "$0" | sed 's/^# \{0,1\}//' >&2; exit 2; }
in=$(realpath "$1") out=$(realpath -m "$2")
cd "$(dirname "$0")/.." || exit 2
: "${BOLT_TRAIN:=for s in modules/php-src/Zend/bench.php modules/php-src/Zend/micro_bench.php perf/bench/suite/*.php; do \"\$BOLT_BIN\" -d memory_limit=1G \"\$s\" > /dev/null 2>&1; done; scripts/train/app.sh \"\$BOLT_BIN\"; scripts/train/serve.py \"\$BOLT_BIN\"}"
[ -f modules/php-src/Zend/bench.php ] || { echo "bolt-build: no php-src tests: run scripts/fetch-phpt-tests.sh" >&2; exit 2; }
bolt=${BOLT:-$(command -v llvm-bolt-21 || command -v llvm-bolt)}
[ -x "$bolt" ] || { echo "bolt-build: no llvm-bolt (apt install bolt-21)" >&2; exit 2; }
merge=$(command -v merge-fdata-21 || command -v merge-fdata || echo "$(dirname "$(realpath "$bolt")")/merge-fdata")
[ -x "$merge" ] || { echo "bolt-build: no merge-fdata beside $bolt" >&2; exit 2; }
readelf -S "$in" | grep -q '\.rela\.text' || { echo "bolt-build: $in has no relocations: link it with -Wl,--emit-relocs" >&2; exit 2; }
readelf -h "$in" | grep -q 'Type: *EXEC' || { echo "bolt-build: $in is position-independent: build it with scripts/nopie-build.sh" >&2; exit 2; }
mkdir -p "$(dirname "$out")" || exit 2
inst=$out.bolt-inst prof=$out.fdata
rm -f "$prof" "$prof".*
# In three parts, each with a training of its own that counts a third of the functions
# (those whose name's length leaves 0, 1 or 2 when divided by 3): instrumenting all of them
# at once takes more than 10 GB of memory, a third 6 GB. The counts are added up below.
# BUZZS_OP_PAIRS: the op handlers count themselves. BOLT gives up on a function that ends in
# an indirect jump from a block without a `pop` (it might be a jump table it did not
# recognise; -v 2 says "rejected potential indirect tail call"), and so end two thirds of
# the handlers: neither counted nor, without a count, moved. (-strict, which trusts such
# jumps, wants every function of the executable rewritten, assembly too, and crashes.)
for part in 0 1 2; do
    echo "bolt-build: 1/3 instrumented copy, part $((part + 1)) of 3"
    "$bolt" "$in" -instrument -funcs=".{$part}(...)*" -o "$inst" \
        --instrumentation-file="$prof.$part" --instrumentation-file-append-pid > "$out.bolt-inst.log" 2>&1 ||
        { echo "bolt-build: instrumenting failed, see $out.bolt-inst.log" >&2; exit 2; }
    echo "bolt-build: 2/3 training"
    BUZZS_OP_PAIRS=$prof.pairs.$part BOLT_TESTS=$prof.tests BOLT_BIN=$inst sh -c "$BOLT_TRAIN"
done
# The benchmarks' loops must not decide the order of the application's functions, and the
# tests say what can run, not how often.
scripts/bolt-op-pairs.py --weigh "$prof" "$prof.pairs" "$prof.tests" ||
    { echo "bolt-build: the training wrote no profile ($prof.<part>.<pid>.fdata)" >&2; exit 2; }
# (Every part counts all pairs: one is enough, that of the copy still there.)
scripts/bolt-op-pairs.py "$inst" "$in" "$prof".pairs.2.* > "$out.handlers.fdata" ||
    { echo "bolt-build: the training counted no op handlers ($prof.pairs.<part>.<pid>)" >&2; exit 2; }
rm -f "$prof".pairs.* "$prof".tests
ls "$prof".* > /dev/null 2>&1 || { echo "bolt-build: the training wrote no profile ($prof.<part>.<pid>)" >&2; exit 2; }
# One file per process and part (`<prof>.<part>.<pid>.fdata`): the same branch's counts added up.
"$merge" -o "$prof" "$out.handlers.fdata" "$prof".* > /dev/null 2>&1 || { echo "bolt-build: merging the profiles failed" >&2; exit 2; }
echo "bolt-build: profile of $(ls "$prof".* | wc -l) process(es), $(wc -l < "$prof") branches"
rm -f "$prof".*
echo "bolt-build: 3/3 rewrite"
strip=-remove-symtab
[ -z "${BOLT_SYMBOLS:-}" ] || strip=
"$bolt" "$in" -o "$out" -data="$prof" -reorder-blocks=ext-tsp -reorder-functions=cdsort \
    -split-functions -split-all-cold -split-eh -dyno-stats $strip > "$out.bolt.log" 2>&1 ||
    { echo "bolt-build: rewrite failed, see $out.bolt.log" >&2; exit 2; }
scripts/bolt-op-pairs.py --check "$out" ||
    { echo "bolt-build: hot op handlers are missing from the layout (see BUZZS_OP_PAIRS above)" >&2; exit 2; }
[ -n "${BOLT_KEEP:-}" ] || rm -f "$inst" "$prof" "$out.handlers.fdata" "$out.bolt-inst.log"
echo "bolt-build: done: $out (log: $out.bolt.log)"
