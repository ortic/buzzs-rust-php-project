// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Compiled units kept for the next requests of a VM: the VM's own script
//! cache, and the kept evals.

use php_vm::{Vm, VmOptions};
use std::cell::RefCell;
use std::io::Write;
use std::rc::Rc;

#[derive(Clone, Default)]
struct Sink(Rc<RefCell<Vec<u8>>>);

impl Write for Sink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A file kept for later requests uses a literal the request had interned
/// before it compiled the file (from code it did not keep): the string
/// lives as long as the file's code does.
#[test]
fn a_kept_files_literal_interned_earlier_in_the_request_outlives_it() {
    let dir = std::env::temp_dir().join(format!("php-vm-kept-literal-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let file = dir.join("f.php");
    std::fs::write(
        &file,
        "<?php return function () { return 'a literal two files share ' . strlen(__FILE__ . 'x'); };",
    )
    .expect("write");
    let first = format!(
        "<?php eval(\"echo 'a literal two files share ', 1;\"); $f = include '{}'; echo strlen($f());",
        file.display()
    );
    let second = format!(
        "<?php $f = include '{}'; echo substr($f(), 0, 26);",
        file.display()
    );
    let sink = Sink::default();
    let mut vm = Vm::new(&VmOptions::default(), Box::new(sink.clone()));
    vm.run_script(first.as_bytes(), "first.php");
    vm.request_reset();
    sink.0.borrow_mut().clear();
    vm.run_script(second.as_bytes(), "second.php");
    assert_eq!(
        String::from_utf8_lossy(&sink.0.borrow()),
        "a literal two files share "
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Evaluates the same strings several times in each of three requests that
/// declare another `A`, `g()` and `PER_REQUEST` each.
const EVALS: &str = r#"<?php
define('PER_REQUEST', NUMBER); function j($v) { if (is_array($v)) { $o = ''; foreach ($v as $e) { $o .= ($o === '' ? '' : ',') . j($e); } return '[' . $o . ']'; } return is_string($v) ? '"' . $v . '"' : ($v === true ? 'true' : (string) $v); }
if (NUMBER % 2) { class A { const X = [PER_REQUEST]; static function f() { return 'odd'; } } function g() { return 'g-odd'; } }
else { class A { const X = PER_REQUEST; static function f() { return 'even'; } } function g() { return 'g-even'; } }
$code = <<<'X'
use A as B;
$t = 'from the evaluated code';
return function ($x) use ($t) {
    static $n = 0;
    $n++;
    $in = static fn () => [B::X, PER_REQUEST, B::f(), g(), PHP_VERSION_ID > 80000, E_ALL];
    return j([$x, $t, $n, $in(), strlen('constant')]);
};
X;
$plain = 'return static fn () => 1;';
$fs = [];
for ($i = 0; $i < 3; $i++) {
    $f = eval($code); $fs[] = $f; echo $f($i), $f($i), "\n";
    $s[] = eval($plain);
}
echo $fs[0](9), "\n";
var_dump($fs[0] === $fs[1], $s[0] === $s[1], $s[1] === $s[2]);
function again($code, $depth) { $f = eval($code); return $depth ? again($code, $depth - 1) . $f($depth) : $f(0); }
echo again($code, 2), "\n";
foreach (['return function () { return 1; };', 'return function () { return 2; };'] as $c) { $f = eval($c); echo $f(); }
$f = eval('return function () { throw new Exception("e"); };');
try { $f(); } catch (Exception $e) { echo $e->getFile(), ':', $e->getLine(), "\n"; }
$r = new ReflectionFunction($fs[2]); echo $r->getFileName(), ' ', $r->getStartLine(), "\n";
"#;

/// Eval'd code kept from an earlier eval, of this request or one before,
/// behaves as freshly compiled code: every eval's closures are new
/// declarations with static variables of their own, and run with the
/// classes, functions and constants of the request. Expected output from
/// `php8.5 -n`, one process per request.
#[test]
fn evaluated_again_as_compiled_again() {
    let sink = Sink::default();
    let mut vm = Vm::new(&VmOptions::default(), Box::new(sink.clone()));
    for n in 1..=3 {
        sink.0.borrow_mut().clear();
        vm.run_script(
            EVALS.replace("NUMBER", &n.to_string()).as_bytes(),
            "/t/index.php",
        );
        vm.request_reset();
        let (x, which) = if n % 2 == 1 {
            (format!("[{n}]"), "odd")
        } else {
            (n.to_string(), "even")
        };
        let call = |arg: u32, count: u32| {
            format!(
                "[{arg},\"from the evaluated code\",{count},\
                 [{x},{n},\"{which}\",\"g-{which}\",true,30719],8]"
            )
        };
        let mut expected = String::new();
        for i in 0..3 {
            expected += &format!("{}{}\n", call(i, 1), call(i, 2));
        }
        expected += &format!("{}\n", call(9, 3));
        expected += "bool(false)\nbool(false)\nbool(false)\n";
        expected += &format!("{}{}{}\n", call(0, 1), call(1, 1), call(2, 1));
        expected += "12/t/index.php(26) : eval()'d code:1\n/t/index.php(18) : eval()'d code 3\n";
        assert_eq!(
            String::from_utf8_lossy(&sink.0.borrow()),
            expected,
            "request {n}"
        );
    }
}
