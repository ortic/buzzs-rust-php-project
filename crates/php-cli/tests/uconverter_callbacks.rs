// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! The callbacks of `UConverter` subclasses (ext/intl/converter): what they
//! see of the converter during a conversion, and when ICU calls them for
//! `REASON_CLOSE` and `REASON_CLONE`.

use std::io::Write;
use std::process::{Command, Stdio};

/// The output of `source` under the CLI, read from standard input.
fn run(source: &str) -> String {
    let mut child = Command::new(env!("CARGO_BIN_EXE_php"))
        .args(["-n", "-d", "log_errors=0", "-d", "display_errors=1"])
        .args(["-d", "fatal_error_backtraces=0"])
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

/// PHP 8.5's output: the getters, `setSubstChars()` and a nested `convert()`.
#[test]
fn callbacks_use_the_converter_during_a_conversion() {
    assert_eq!(
        run(r##"<?php
class C extends UConverter {
  public $depth = 0; public $log = true;
  function show($w) { echo $w, ' ', var_export($this->getSourceEncoding(), true), ' ', var_export($this->getDestinationEncoding(), true), ' ', $this->getSourceType(), ' ', $this->getDestinationType(), ' ', bin2hex((string)$this->getSubstChars()), ' ', $this->getErrorCode(), ' ', $this->getErrorMessage(), "\n"; }
  function toUCallback($reason, $source, $codeUnits, &$error): array|string|int|null { 
    echo str_repeat(' ', $this->depth), 'to ', UConverter::reasonText($reason), ' ', bin2hex((string)$source), "\n";
    if ($reason > 2 || $this->depth) return parent::toUCallback($reason, $source, $codeUnits, $error);
    $this->depth++;
    $this->show('in');
    var_dump($this->setSubstChars('?')); $this->show('q');
    var_dump($this->setSubstChars('')); $this->show('empty');
    var_dump($this->setSubstChars('toolongsubst')); $this->show('long');
    var_dump($this->setSubstChars('!')); 
    var_dump($this->convert("ab\xffc"));
    $this->show('after');
    var_dump($this->convert("x", true));

    $this->depth--;
    $r = parent::toUCallback($reason, $source, $codeUnits, $error); var_dump($r, $error); return $r;
  }
  function fromUCallback($reason, $source, $codePoint, &$error): array|string|int|null { 
    echo str_repeat(' ', $this->depth), 'from ', UConverter::reasonText($reason), ' ', json_encode($source), "\n";
    if ($reason > 2 || $this->depth) return parent::fromUCallback($reason, $source, $codePoint, $error);
    $this->depth++;
    $this->show('fin'); var_dump($this->setSubstChars('#')); var_dump($this->convert("z\u{20ac}")); $this->show('fafter');
    $this->depth--;
    $r = parent::fromUCallback($reason, $source, $codePoint, $error); var_dump($r, $error); return $r;
  }
}
$c = new C('ascii', 'utf-8');
var_dump($c->convert("a\xffb\u{e9}c")); $c->show('end');
var_dump($c->convert("a\xffb"));
"##),
        r##"to REASON_RESET 
to REASON_ILLEGAL 62c3a963
in 'UTF-8' 'US-ASCII' 4 26 efbfbd 0 U_ZERO_ERROR
bool(true)
q 'UTF-8' 'US-ASCII' 4 26 3f 0 U_ZERO_ERROR
bool(false)
empty 'UTF-8' 'US-ASCII' 4 26 3f 0 U_ZERO_ERROR
bool(false)
long 'UTF-8' 'US-ASCII' 4 26 3f 0 U_ZERO_ERROR
bool(true)
 to REASON_RESET 
 to REASON_ILLEGAL 63
 to REASON_RESET 
 to REASON_ILLEGAL 63
 from REASON_RESET []
 from REASON_RESET []
string(4) "ab!c"
after 'UTF-8' 'US-ASCII' 4 26 21 0 U_ZERO_ERROR
 to REASON_RESET 
 to REASON_RESET 
 from REASON_RESET []
 from REASON_RESET []
string(1) "x"
string(1) "!"
int(0)
to REASON_RESET 
to REASON_ILLEGAL 62c3a963
in 'UTF-8' 'US-ASCII' 4 26 21 0 U_ZERO_ERROR
bool(true)
q 'UTF-8' 'US-ASCII' 4 26 3f 0 U_ZERO_ERROR
bool(false)
empty 'UTF-8' 'US-ASCII' 4 26 3f 0 U_ZERO_ERROR
bool(false)
long 'UTF-8' 'US-ASCII' 4 26 3f 0 U_ZERO_ERROR
bool(true)
 to REASON_RESET 
 to REASON_ILLEGAL 63
 to REASON_RESET 
 to REASON_ILLEGAL 63
 from REASON_RESET []
 from REASON_RESET []
string(4) "ab!c"
after 'UTF-8' 'US-ASCII' 4 26 21 0 U_ZERO_ERROR
 to REASON_RESET 
 to REASON_RESET 
 from REASON_RESET []
 from REASON_RESET []
string(1) "x"
string(1) "!"
int(0)
from REASON_RESET []
from REASON_UNASSIGNED [233]
fin 'UTF-8' 'US-ASCII' 4 26 21 0 U_ZERO_ERROR
bool(true)
 to REASON_RESET 
 to REASON_RESET 
 from REASON_RESET []
 from REASON_UNASSIGNED [8364]
 from REASON_RESET []
 from REASON_UNASSIGNED [8364]
string(2) "z#"
fafter 'UTF-8' 'US-ASCII' 4 26 23 0 U_ZERO_ERROR
string(1) "#"
int(0)
from REASON_RESET []
from REASON_UNASSIGNED [233]
fin 'UTF-8' 'US-ASCII' 4 26 23 0 U_ZERO_ERROR
bool(true)
 to REASON_RESET 
 to REASON_RESET 
 from REASON_RESET []
 from REASON_UNASSIGNED [8364]
 from REASON_RESET []
 from REASON_UNASSIGNED [8364]
string(2) "z#"
fafter 'UTF-8' 'US-ASCII' 4 26 23 0 U_ZERO_ERROR
string(1) "#"
int(0)
string(5) "a!b#c"
end 'UTF-8' 'US-ASCII' 4 26 23 0 U_ZERO_ERROR
to REASON_RESET 
to REASON_ILLEGAL 62
in 'UTF-8' 'US-ASCII' 4 26 23 0 U_ZERO_ERROR
bool(true)
q 'UTF-8' 'US-ASCII' 4 26 3f 0 U_ZERO_ERROR
bool(false)
empty 'UTF-8' 'US-ASCII' 4 26 3f 0 U_ZERO_ERROR
bool(false)
long 'UTF-8' 'US-ASCII' 4 26 3f 0 U_ZERO_ERROR
bool(true)
 to REASON_RESET 
 to REASON_ILLEGAL 63
 to REASON_RESET 
 to REASON_ILLEGAL 63
 from REASON_RESET []
 from REASON_RESET []
string(4) "ab!c"
after 'UTF-8' 'US-ASCII' 4 26 21 0 U_ZERO_ERROR
 to REASON_RESET 
 to REASON_RESET 
 from REASON_RESET []
 from REASON_RESET []
string(1) "x"
string(1) "!"
int(0)
to REASON_RESET 
to REASON_ILLEGAL 62
in 'UTF-8' 'US-ASCII' 4 26 21 0 U_ZERO_ERROR
bool(true)
q 'UTF-8' 'US-ASCII' 4 26 3f 0 U_ZERO_ERROR
bool(false)
empty 'UTF-8' 'US-ASCII' 4 26 3f 0 U_ZERO_ERROR
bool(false)
long 'UTF-8' 'US-ASCII' 4 26 3f 0 U_ZERO_ERROR
bool(true)
 to REASON_RESET 
 to REASON_ILLEGAL 63
 to REASON_RESET 
 to REASON_ILLEGAL 63
 from REASON_RESET []
 from REASON_RESET []
string(4) "ab!c"
after 'UTF-8' 'US-ASCII' 4 26 21 0 U_ZERO_ERROR
 to REASON_RESET 
 to REASON_RESET 
 from REASON_RESET []
 from REASON_RESET []
string(1) "x"
string(1) "!"
int(0)
from REASON_RESET []
from REASON_RESET []
string(3) "a!b"
to REASON_CLOSE 
from REASON_CLOSE []
to REASON_CLOSE 
from REASON_CLOSE []
"##
    );
}

/// PHP 8.5's output: no wait for the end of the script.
#[test]
fn a_converter_closes_with_its_object_or_a_new_encoding() {
    assert_eq!(
        run(r##"<?php
class C extends UConverter {
  public $n; public $x;
  function toUCallback(int $reason, string $source, string $codeUnits, &$error): array|string|int|null { echo $this->n, " to ", UConverter::reasonText($reason), "\n"; return null; }
  function fromUCallback(int $reason, array $source, int $codePoint, &$error): array|string|int|null { echo $this->n, " from ", UConverter::reasonText($reason), "\n"; return null; }
}
$c = new C('ascii', 'utf-8'); $c->n = 1; echo "a\n"; unset($c); echo "b\n";
$e = new C('latin1', 'utf-8'); $e->n = 3; $e->setSourceEncoding('ascii'); echo "set\n"; $w = WeakReference::create($e); $e = null; var_dump($w->get());
class D extends C { function __destruct() { echo $this->n, " destruct\n"; } }
function f() { $c = new D; $c->n = 4; } f(); echo "f\n";
$c = new D; $c->n = 5; $c->x = $c; $c = null; echo "cycle\n"; var_dump(gc_collect_cycles());
$c = new D; $c->n = 6; echo "end\n";
"##),
        r##"a
1 to REASON_CLOSE
1 from REASON_CLOSE
1 to REASON_CLOSE
1 from REASON_CLOSE
b
3 to REASON_CLOSE
3 from REASON_CLOSE
set
3 to REASON_CLOSE
3 from REASON_CLOSE
3 to REASON_CLOSE
3 from REASON_CLOSE
NULL
4 destruct
4 to REASON_CLOSE
4 from REASON_CLOSE
4 to REASON_CLOSE
4 from REASON_CLOSE
f
cycle
5 destruct
5 to REASON_CLOSE
5 from REASON_CLOSE
5 to REASON_CLOSE
5 from REASON_CLOSE
int(1)
end
6 destruct
6 to REASON_CLOSE
6 from REASON_CLOSE
6 to REASON_CLOSE
6 from REASON_CLOSE
"##
    );
}

/// `REASON_CLONE` comes from ICU's `ucnv_clone()`, to the original. (PHP
/// 8.5 crashes after that; master repaired the copy's callbacks.)
#[test]
fn a_clone_works_and_reports_its_making() {
    assert_eq!(
        run(r##"<?php
class C extends UConverter {
  public $n;
  function toUCallback(int $reason, string $source, string $codeUnits, &$error): array|string|int|null { echo $this->n, " to ", UConverter::reasonText($reason), "\n"; return parent::toUCallback($reason, $source, $codeUnits, $error); }
  function fromUCallback(int $reason, array $source, int $codePoint, &$error): array|string|int|null { echo $this->n, " from ", UConverter::reasonText($reason), "\n"; return parent::fromUCallback($reason, $source, $codePoint, $error); }
}
$c = new C('ascii', 'utf-8'); $c->n = 1; $c->setSubstChars('?');
$d = clone $c; $d->n = 2; echo "cloned\n"; var_dump($d->convert("a\xffb"), $d->getSubstChars(), $d->getSourceEncoding());
unset($c); echo "x\n"; unset($d); echo "end\n";
$e = new C('latin1', 'utf-8'); $e->n = 3; $e->setSourceEncoding('ascii'); echo "set\n";
"##),
        r##"1 to REASON_CLONE
1 from REASON_CLONE
1 to REASON_CLONE
1 from REASON_CLONE
cloned
2 to REASON_RESET
2 to REASON_ILLEGAL
2 to REASON_RESET
2 to REASON_ILLEGAL
2 from REASON_RESET
2 from REASON_RESET
string(3) "a?b"
string(1) "?"
string(5) "UTF-8"
1 to REASON_CLOSE
1 from REASON_CLOSE
1 to REASON_CLOSE
1 from REASON_CLOSE
x
2 to REASON_CLOSE
2 from REASON_CLOSE
2 to REASON_CLOSE
2 from REASON_CLOSE
end
3 to REASON_CLOSE
3 from REASON_CLOSE
set
3 to REASON_CLOSE
3 from REASON_CLOSE
3 to REASON_CLOSE
3 from REASON_CLOSE
"##
    );
}
